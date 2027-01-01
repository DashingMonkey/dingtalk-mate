//! 端到端：构造一个迷你加密钉钉库 → 解密快照 → 扫描消息 → 项目与多对多关联匹配 → 两阶段 AI 分诊/分析 → 完成或作废。

use std::{
    fs,
    io::{Read, Write},
    net::TcpListener,
    path::Path,
    thread,
};

use aes::cipher::{BlockEncrypt, KeyInit, generic_array::GenericArray};
use base64::Engine as _;
use dingtalk_mate_core::{
    DEFAULT_DINGTALK_SOURCE_ID, Service,
    dingtalk::{
        crypto,
        snapshot::{Snapshot, build_snapshot},
    },
    model::{
        AuditExportInput, AuditTodoExportInput, BindingInput, ModelSaveInput, ProjectInput,
        Settings, now_ms,
    },
};
use rusqlite::{Connection, params};

const MY_UID: i64 = 1000;
const SALT: &str = "test-salt-123";

/// 启动一个极简本地 OpenAI 兼容 mock 服务：
/// - 分诊请求（不含 `"tools"`）立即返回 400，触发本地启发式分诊兜底（无退避等待）；
/// - 分析请求（含 `"tools"`）返回带 `## 定位结论` 与 `## 建议回复` 的标准响应。
fn start_mock_llm_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        for incoming in listener.incoming() {
            let Ok(mut stream) = incoming else {
                break;
            };
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
            let mut req = Vec::new();
            let mut buf = [0u8; 4096];
            let mut header_end = None;
            let mut content_len = 0usize;
            while let Ok(n) = stream.read(&mut buf) {
                if n == 0 {
                    break;
                }
                req.extend_from_slice(&buf[..n]);
                if header_end.is_none()
                    && let Some(pos) = req.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let headers = String::from_utf8_lossy(&req[..pos]);
                    for line in headers.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                if let Some(end) = header_end
                    && req.len() >= end + content_len
                {
                    break;
                }
            }
            let body_bytes = header_end.map(|e| &req[e..]).unwrap_or(&[]);
            let parsed: serde_json::Value =
                serde_json::from_slice(body_bytes).unwrap_or(serde_json::Value::Null);
            let is_detection = parsed.get("tools").is_some();
            let (status, body) = if is_detection {
                let msg_count = parsed
                    .get("messages")
                    .and_then(|v| v.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0);
                if msg_count <= 2 {
                    (
                        "200 OK",
                        r#"{"choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":"","tool_calls":[{"id":"call_1","type":"function","function":{"name":"list_dir","arguments":"{}"}}]}}],"usage":{"prompt_tokens":1200,"completion_tokens":180,"total_tokens":1380,"prompt_tokens_details":{"cached_tokens":600}}}"#
                            .to_string(),
                    )
                } else {
                    (
                        "200 OK",
                        r###"{"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"## 定位结论\n- **根因定位**：在本地项目定位到核心处理分支空值判断缺失。\n## 建议回复\n已定位原因，稍后补上判空修复。"}}],"usage":{"prompt_tokens":1800,"completion_tokens":320,"total_tokens":2120,"prompt_tokens_details":{"cached_tokens":1100},"completion_tokens_details":{"reasoning_tokens":150}}}"###
                            .to_string(),
                    )
                }
            } else {
                let user_prompt = parsed
                    .pointer("/messages/1/content")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let current_msg = user_prompt
                    .split("【当前消息】\n\"\"\"\n")
                    .nth(1)
                    .and_then(|s| s.split("\n\"\"\"").next())
                    .unwrap_or("");
                let existing_task_id = user_prompt
                    .split("- task_id=")
                    .nth(1)
                    .and_then(|s| s.split(" | ").next())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(tid) = existing_task_id
                    && current_msg.contains("补充一下")
                {
                    let decision = serde_json::json!({
                        "action": "append",
                        "targetTaskId": tid,
                        "intent": "bug",
                        "title": "补充排查线索",
                        "projectIds": [],
                        "needFallback": false,
                        "contextSummary": "",
                        "routingMode": "bound",
                        "routingReason": "同会话后续补充，归并到已有任务"
                    });
                    let payload = serde_json::json!({
                        "choices": [{
                            "finish_reason": "stop",
                            "message": {
                                "role": "assistant",
                                "content": decision.to_string()
                            }
                        }],
                        "usage": {
                            "prompt_tokens": 500,
                            "completion_tokens": 100,
                            "total_tokens": 600
                        }
                    });
                    ("200 OK", payload.to_string())
                } else {
                    (
                        "400 Bad Request",
                        r#"{"error":{"message":"mock triage fallback"}}"#.to_string(),
                    )
                }
            };
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    format!("http://{addr}/v1")
}

fn configure_mock_model(service: &Service, base_url: &str) {
    service
        .save_model_settings(ModelSaveInput {
            preset_id: Some("ollama".into()),
            base_url: base_url.to_string(),
            model: "mock-model".into(),
            thinking: Some("default".into()),
            timeout_secs: Some(15),
            api_key: None,
            clear_key: false,
        })
        .unwrap();
}

fn encrypt_pages(plain: &[u8], key: &[u8; 16]) -> Vec<u8> {
    let cipher = aes::Aes128::new(GenericArray::from_slice(key));
    let mut out = plain.to_vec();
    for page in out.as_chunks_mut::<4096>().0 {
        for chunk in page.as_chunks_mut::<16>().0 {
            cipher.encrypt_block(GenericArray::from_mut_slice(chunk));
        }
    }
    out
}

fn create_account(root: &Path) -> std::path::PathBuf {
    let account_dir = root.join("abcdef123456_v3");
    fs::create_dir_all(account_dir.join("DBFiles")).unwrap();
    let user_config = format!("{{\"salt\":\"{SALT}\"}}");
    fs::write(
        account_dir.join("user_config"),
        base64::engine::general_purpose::STANDARD.encode(user_config),
    )
    .unwrap();

    let plain_path = root.join("plain.db");
    {
        let conn = Connection::open(&plain_path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE tbconversation (
              cid TEXT, type INTEGER, title TEXT, memberCount INTEGER, createAt INTEGER, lastModify INTEGER,
              unreadCount INTEGER, top INTEGER, ownerId INTEGER, isNotification INTEGER, extension TEXT, status INTEGER
            );
            CREATE TABLE tbuser_profile_v2 (uid INTEGER, nick TEXT, realName TEXT, userType INTEGER);
            CREATE TABLE tbuser_group_nick (cid TEXT, uid INTEGER, groupNick TEXT);
            CREATE TABLE tbmsg_000 (
              mid INTEGER, cid TEXT, senderId INTEGER, createdAt INTEGER, contentType INTEGER, content TEXT,
              recallStatus INTEGER, atIds TEXT, attachments TEXT, creatorType INTEGER
            );
            "#,
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tbuser_profile_v2 VALUES (1000, 'me', '我自己', 0), (2000, 'zs', '张三', 0), (3000, 'bot', '机器人', 2)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tbuser_group_nick VALUES ('g1', 2000, '张三（后端）')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tbconversation VALUES ('g1', 0, '电商中台研发群', 12, 0, 5000, 0, 0, 0, 0, '', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tbconversation VALUES ('1000:2000', 1, '', 0, 0, 4000, 0, 0, 0, 0, '', 1)",
            [],
        )
        .unwrap();

        let text_content = |text: &str| format!("{{\"text\":\"{text}\"}}");
        // 使用近期时间戳，确保落在「最近 1 小时回补窗口」内
        let base = now_ms() - 10 * 60 * 1000;
        let insert = |mid: i64,
                      cid: &str,
                      sender: i64,
                      at: i64,
                      ct: i64,
                      content: &str,
                      recall: i64,
                      at_ids: &str,
                      creator: i64| {
            conn.execute(
                "INSERT INTO tbmsg_000 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, '[]', ?9)",
                params![
                    mid,
                    cid,
                    sender,
                    base + at,
                    ct,
                    content,
                    recall,
                    at_ids,
                    creator
                ],
            )
            .unwrap();
        };
        // 1) 群里 @我 → 应命中群关联项目并新建待办
        insert(
            1,
            "g1",
            2000,
            10_000,
            1,
            &text_content("@1000 下单接口报 500 了，是不是 bug？"),
            0,
            "{\"1000\":\"我自己\"}",
            0,
        );
        // 2) 群里没 @我 → 忽略
        insert(
            2,
            "g1",
            2000,
            10_100,
            1,
            &text_content("今天下午开会"),
            0,
            "{}",
            0,
        );
        // 9) 单聊里我先主动发起的提问（早于对方回复）→ 应并入对方回复触发的任务时间线
        insert(
            9,
            "1000:2000",
            1000,
            10_150,
            1,
            &text_content("首页推荐那块的数据口径帮我看下"),
            0,
            "{}",
            0,
        );
        // 3) 单聊 → 应命中联系人关联项目
        insert(
            3,
            "1000:2000",
            2000,
            10_200,
            1,
            &text_content("能不能把首页推荐相关的 sql 发我一下"),
            0,
            "{}",
            0,
        );
        // 4) 机器人 @我 → 过滤
        insert(
            4,
            "g1",
            3000,
            10_300,
            1,
            &text_content("@1000 机器人提醒"),
            0,
            "{\"1000\":\"我自己\"}",
            0,
        );
        // 5) 系统消息 → 过滤
        insert(
            5,
            "g1",
            2000,
            10_400,
            1,
            &text_content("@1000 系统提示"),
            0,
            "{\"1000\":\"我自己\"}",
            2,
        );
        // 6) 我自己发的 → 记录到已有未完成任务的时间线，不单独建新任务
        insert(
            6,
            "g1",
            1000,
            10_500,
            1,
            &text_content("我先看一下 OrderService"),
            0,
            "{}",
            0,
        );
        // 7) 富文本 @我 → 应命中或自动归并
        insert(
            7,
            "g1",
            2000,
            10_600,
            1200,
            "{\"text\":\"\",\"attachments\":[{\"extension\":{\"markdown\":\"> ###### 引用\\n补充一下：优惠券计算好像有空指针\\n---\\n帮我看下 OrderService\"}}]}",
            0,
            "{\"1000\":\"我自己\"}",
            0,
        );
        // 8) 已撤回 → SQL 过滤
        insert(
            8,
            "g1",
            2000,
            10_700,
            1,
            &text_content("@1000 撤回了"),
            1,
            "{\"1000\":\"我自己\"}",
            0,
        );
    }

    let plain = fs::read(&plain_path).unwrap();
    let key = crypto::derive_key_v3(&MY_UID.to_string(), SALT);
    let encrypted = encrypt_pages(&plain, &key);
    fs::write(account_dir.join("DBFiles").join("dingtalk.db"), encrypted).unwrap();
    account_dir
}

#[test]
fn snapshot_decrypts_and_reads_messages() {
    let root = tempfile::tempdir().unwrap();
    let account_dir = create_account(root.path());

    assert!(crypto::check_key(&account_dir, &MY_UID.to_string()));

    let out_dir = root.path().join("snapshots");
    let info = build_snapshot(&account_dir, &MY_UID.to_string(), &out_dir).unwrap();
    assert!(info.size > 0);
    assert_eq!(info.wal_frames, 0);

    let snap = Snapshot::open(&info.path, MY_UID).unwrap();
    assert_eq!(snap.conversations.len(), 2);
    assert_eq!(snap.conversation("g1").unwrap().title, "电商中台研发群");
    assert_eq!(snap.conversation("1000:2000").unwrap().conv_type, "single");
    assert_eq!(snap.conversation("1000:2000").unwrap().title, "张三");
    assert_eq!(snap.conversation("1000:2000").unwrap().other_uid, "2000");

    let msgs = snap.fetch_messages(0).unwrap();
    assert_eq!(msgs.len(), 8);

    let m1 = msgs.iter().find(|m| m.mid == 1).unwrap();
    assert!(m1.mentions_me);
    assert_eq!(m1.sender_name, "张三（后端）");
    assert_eq!(m1.text, "@我自己 下单接口报 500 了，是不是 bug？");

    let m4 = msgs.iter().find(|m| m.mid == 4).unwrap();
    assert!(m4.sender_is_bot);
    let m5 = msgs.iter().find(|m| m.mid == 5).unwrap();
    assert!(m5.is_system);
    let m6 = msgs.iter().find(|m| m.mid == 6).unwrap();
    assert!(m6.is_mine);

    let m7 = msgs.iter().find(|m| m.mid == 7).unwrap();
    assert!(m7.mentions_me);
    assert!(!m7.text.contains("> ######"));
    assert!(m7.text.contains("优惠券计算好像有空指针"));

    // 按会话取历史：只返回该会话、未撤回的消息，limit 取最近 N 条
    let g1_history = snap.conversation_history("g1", 0, i64::MAX, 20).unwrap();
    assert_eq!(g1_history.len(), 6);
    assert!(g1_history.iter().all(|m| m.cid == "g1"));
    let latest_two = snap.conversation_history("g1", 0, i64::MAX, 2).unwrap();
    assert_eq!(latest_two.len(), 2);
    assert_eq!(latest_two.last().unwrap().mid, 7);
}

#[test]
fn service_ingests_projects_bindings_and_runs_detection() {
    let root = tempfile::tempdir().unwrap();
    let account_dir = create_account(root.path());
    let data_dir = root.path().join("app-data");
    let shop_dir = root.path().join("repo-shop");
    let rec_dir = root.path().join("repo-rec");
    let billing_dir = root.path().join("repo-billing");
    fs::create_dir_all(&shop_dir).unwrap();
    fs::create_dir_all(&rec_dir).unwrap();
    fs::create_dir_all(&billing_dir).unwrap();
    let shop_path = shop_dir.to_string_lossy().to_string();
    let rec_path = rec_dir.to_string_lossy().to_string();
    let billing_path = billing_dir.to_string_lossy().to_string();

    let mock_url = start_mock_llm_server();
    let service = Service::new(&data_dir, "test").unwrap();
    configure_mock_model(&service, &mock_url);
    service
        .save_settings(Settings {
            dingtalk_dir: account_dir.to_string_lossy().to_string(),
            uid: MY_UID.to_string(),
            ..Settings::default()
        })
        .unwrap();

    let shop = service
        .save_project(ProjectInput {
            id: None,
            name: "电商订单服务".into(),
            aliases: vec!["shop".into(), "OrderService".into()],
            path: shop_path.clone(),
            notes: "订单与优惠券核心".into(),
        })
        .unwrap();
    let rec = service
        .save_project(ProjectInput {
            id: None,
            name: "首页推荐服务".into(),
            aliases: vec!["rec".into(), "推荐".into()],
            path: rec_path.clone(),
            notes: "推荐召回与 SQL 报表".into(),
        })
        .unwrap();

    service
        .save_binding(BindingInput {
            id: None,
            source: Some(DEFAULT_DINGTALK_SOURCE_ID.into()),
            kind: "group".into(),
            target_id: "g1".into(),
            target_name: "电商中台研发群".into(),
            project_ids: vec![shop.id.clone()],
            trigger_mode: None,
            hint: "本群看 release/1.2 分支".into(),
            enabled: true,
        })
        .unwrap();
    service
        .save_binding(BindingInput {
            id: None,
            source: Some(DEFAULT_DINGTALK_SOURCE_ID.into()),
            kind: "direct".into(),
            target_id: "2000".into(),
            target_name: "张三".into(),
            project_ids: vec![rec.id.clone(), shop.id.clone()],
            trigger_mode: None,
            hint: String::new(),
            enabled: true,
        })
        .unwrap();

    // 游标从 0 开始回放
    {
        let conn = Connection::open(data_dir.join("dingtalkmate.db")).unwrap();
        conn.execute(
            "INSERT INTO meta (key, value) VALUES ('cursor_ms:dingtalk:main', '0')
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [],
        )
        .unwrap();
    }

    let changed = service.poll_source(true).unwrap();
    assert!(changed);
    // 明文快照在成功返回后必须被清理，不留在应用数据目录
    let snapshot_files = std::fs::read_dir(data_dir.join("snapshots"))
        .map(|it| it.flatten().count())
        .unwrap_or(0);
    assert_eq!(snapshot_files, 0, "轮询结束后不应残留明文快照");

    let bootstrap = service.bootstrap().unwrap();
    // g1 的第 1 条新建任务，第 6 条（我自己）和第 7 条（补充一下）自动归并到 g1 任务；单聊第 3 条新建任务
    assert_eq!(bootstrap.todos.len(), 2);
    assert_eq!(bootstrap.source.conversation_count, 2);
    assert_eq!(bootstrap.source.message_count, 9);

    let shop_todo = bootstrap.todos.iter().find(|t| t.cid == "g1").unwrap();
    assert_eq!(shop_todo.project_path, shop_path);
    assert_eq!(shop_todo.intent, "bug");
    assert_eq!(shop_todo.custom_prompt, "本群看 release/1.2 分支");
    assert!(
        shop_todo.messages.len() >= 2,
        "后续讨论应自动归并到同一任务时间线"
    );

    let direct_todo = bootstrap
        .todos
        .iter()
        .find(|t| t.cid == "1000:2000")
        .unwrap();
    assert_eq!(direct_todo.intent, "sql");
    assert_eq!(direct_todo.trigger, "direct");
    // 我主动发起、对方回复的对话：时间线应包含我先前发出的提问
    assert_eq!(direct_todo.messages.len(), 2);
    assert!(direct_todo.messages[0].is_mine);
    assert!(direct_todo.messages[0].content.contains("首页推荐"));
    assert!(!direct_todo.messages[1].is_mine);
    assert!(direct_todo.messages[1].content.contains("sql"));

    // 再次同步不重复生成
    let changed_again = service.poll_source(true).unwrap();
    assert!(!changed_again);
    assert_eq!(service.list_todos().unwrap().len(), 2);

    // 真实分析链路检测（对接本地 mock OpenAI 接口）：验证进入 detecting 时先释放锁再回调，且逐轮实时累计 Token 用量
    let mut saw_detecting_in_hook = false;
    let mut live_token_snapshots: Vec<u64> = Vec::new();
    let processed = service
        .run_one_detection_with_hook(|| {
            let snapshot = service.list_todos().unwrap();
            if let Some(detecting) = snapshot.iter().find(|t| t.status == "detecting") {
                saw_detecting_in_hook = true;
                if let Some(u) = &detecting.usage {
                    live_token_snapshots.push(u.total_tokens);
                }
            }
        })
        .unwrap();
    assert!(processed);
    assert!(
        saw_detecting_in_hook,
        "on_started 回调触发时锁应已释放且任务已落库为 detecting"
    );
    assert!(
        live_token_snapshots.len() >= 2,
        "每轮分析完成后应实时落库并推送增量 Token 用量：{live_token_snapshots:?}"
    );
    let after = service.bootstrap().unwrap();
    let reviewing_todo = after
        .todos
        .iter()
        .find(|t| t.status == "reviewing")
        .unwrap();
    let usage = reviewing_todo
        .usage
        .as_ref()
        .expect("分析完成的任务应记录累计 Token 用量");
    // 两轮检测合计 1380 + 2120 = 3500；若是带追问归并的 g1 任务还会额外含分诊 600 tokens
    let expected_base = if reviewing_todo.cid == "g1" { 600 } else { 0 };
    assert_eq!(usage.total_tokens, expected_base + 3500);
    assert_eq!(usage.cached_input_tokens, Some(1700));
    assert_eq!(usage.reasoning_tokens, Some(150));
    assert_eq!(reviewing_todo.usage_model, "mock-model");
    let report_md = reviewing_todo.report_md.as_deref().unwrap_or("");
    assert!(!report_md.is_empty());
    assert!(report_md.contains("根因定位") || report_md.contains("来源位置"));
    assert!(
        !reviewing_todo
            .reply_draft
            .as_deref()
            .unwrap_or("")
            .is_empty()
    );

    // 完成与作废
    let completed = service
        .complete_todo(&reviewing_todo.id, Some("已改好的回复".into()))
        .unwrap();
    assert_eq!(completed.status, "done");
    assert_eq!(completed.reply_draft.as_deref(), Some("已改好的回复"));

    let other_todo = after
        .todos
        .iter()
        .find(|t| t.id != reviewing_todo.id)
        .unwrap();
    let voided = service.void_todo(&other_todo.id).unwrap();
    assert_eq!(voided.status, "voided");

    // 手动改派项目：终态任务保留原状态，仅更新关联项目与路由
    let reassigned_voided = service
        .set_todo_projects(&other_todo.id, std::slice::from_ref(&shop.id))
        .unwrap();
    assert_eq!(reassigned_voided.status, "voided");
    assert_eq!(reassigned_voided.project_ids, vec![shop.id.clone()]);
    assert_eq!(reassigned_voided.project_path, shop_path);
    assert_eq!(reassigned_voided.routing_mode, "manual");
    let cleared_voided = service.set_todo_projects(&other_todo.id, &[]).unwrap();
    assert_eq!(cleared_voided.status, "voided");
    assert!(cleared_voided.project_ids.is_empty());
    assert!(cleared_voided.project_path.is_empty());
    assert_eq!(cleared_voided.routing_mode, "unassigned");
    assert!(
        service
            .set_todo_projects(&other_todo.id, &["non_existent_proj".to_string()])
            .is_err()
    );

    // 停止：pending → stopped 后不会被自动分析
    let requeued = service.recheck_todo(&reviewing_todo.id).unwrap();
    assert_eq!(requeued.status, "pending");
    let stopped = service.stop_todo(&requeued.id).unwrap();
    assert_eq!(stopped.status, "stopped");
    let mut idle_hook_called = false;
    assert!(
        !service
            .run_one_detection_with_hook(|| {
                idle_hook_called = true;
            })
            .unwrap(),
        "已停止的任务不应被自动分析"
    );
    assert!(!idle_hook_called, "无待分析任务时不应触发 on_started 回调");

    // 改派项目：清空旧结果并等待手动重跑
    let reassigned = service
        .set_todo_projects(&stopped.id, std::slice::from_ref(&rec.id))
        .unwrap();
    assert_eq!(reassigned.status, "stopped");
    assert_eq!(reassigned.project_ids, vec![rec.id.clone()]);
    assert_eq!(reassigned.project_path, rec_path);
    assert_eq!(reassigned.routing_mode, "manual");
    assert!(reassigned.report_md.is_none());
    assert!(reassigned.reply_draft.is_none());

    // 按新项目重新分析
    let rerun = service.recheck_todo(&reassigned.id).unwrap();
    assert_eq!(rerun.status, "pending");
    assert!(service.run_one_detection().unwrap());
    let rerun_done = service
        .list_todos()
        .unwrap()
        .into_iter()
        .find(|t| t.id == reassigned.id)
        .unwrap();
    assert_eq!(rerun_done.status, "reviewing");
    assert_eq!(rerun_done.project_ids, vec![rec.id.clone()]);
    assert!(rerun_done.report_md.is_some());
    assert_eq!(
        rerun_done.usage.as_ref().map(|u| u.total_tokens),
        Some(expected_base + 7000),
        "重新分析应累加到该任务总 Token 消耗"
    );

    // 复制答案时提示加入关联：命中新项目且未绑定 → 返回候选；确认后写入自动关联
    let billing = service
        .save_project(ProjectInput {
            id: None,
            name: "计费对账服务".into(),
            aliases: vec!["billing".into()],
            path: billing_path,
            notes: "计费与账单".into(),
        })
        .unwrap();
    let reassigned_billing = service
        .set_todo_projects(&rerun_done.id, std::slice::from_ref(&billing.id))
        .unwrap();
    assert_eq!(reassigned_billing.status, "stopped");
    assert!(reassigned_billing.report_md.is_none());
    service.recheck_todo(&rerun_done.id).unwrap();
    assert!(service.run_one_detection().unwrap());

    let candidates = service.todo_binding_candidates(&rerun_done.id).unwrap();
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].id, billing.id);
    assert!(
        service
            .remember_todo_projects(&rerun_done.id, &["not-exist".into()])
            .is_err()
    );
    let binding = service
        .remember_todo_projects(&rerun_done.id, std::slice::from_ref(&billing.id))
        .unwrap()
        .unwrap();
    assert!(binding.project_ids.contains(&billing.id));
    assert!(binding.auto_project_ids.contains(&billing.id));
    assert!(
        service
            .todo_binding_candidates(&rerun_done.id)
            .unwrap()
            .is_empty(),
        "已加入关联后不应再次提示"
    );
}

#[test]
fn service_saves_model_settings_and_keeps_key_out_of_settings() {
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("app-data");
    let service = Service::new(&data_dir, "test").unwrap();
    let info = service.model_info();
    assert!(!info.has_key);
    assert_eq!(info.preset_id, "deepseek");
    assert_eq!(info.base_url, "https://api.deepseek.com");
    assert_eq!(info.model, "deepseek-flash");

    let saved = service
        .save_model_settings(ModelSaveInput {
            preset_id: Some("deepseek".into()),
            base_url: "https://api.deepseek.com/".into(),
            model: "deepseek-flash".into(),
            thinking: Some("medium".into()),
            timeout_secs: Some(5),
            api_key: Some("sk-secret-123".into()),
            clear_key: false,
        })
        .unwrap();
    assert!(saved.has_key);
    assert_eq!(saved.base_url, "https://api.deepseek.com");
    assert_eq!(saved.thinking, "medium");
    assert_eq!(saved.max_rounds, 24);
    assert_eq!(saved.timeout_secs, 15);

    // 同源修改（DeepSeek 改模型/路径）且不传 apiKey 时保留已有 Key
    let saved_same_origin = service
        .save_model_settings(ModelSaveInput {
            preset_id: Some("deepseek".into()),
            base_url: "https://api.deepseek.com/v1".into(),
            model: "deepseek-v4-pro".into(),
            thinking: Some("high".into()),
            timeout_secs: Some(90),
            api_key: None,
            clear_key: false,
        })
        .unwrap();
    assert!(saved_same_origin.has_key);
    assert_eq!(saved_same_origin.preset_id, "deepseek");
    assert_eq!(saved_same_origin.model, "deepseek-v4-pro");

    // C5 跨源切换（DeepSeek -> 智谱 GLM）且未传新 apiKey：必须强制清除旧 Key，绝不跨源外泄
    let saved_cross_origin = service
        .save_model_settings(ModelSaveInput {
            preset_id: Some("glm".into()),
            base_url: "https://open.bigmodel.cn/api/paas/v4".into(),
            model: "glm-5.3-flash".into(),
            thinking: Some("disabled".into()),
            timeout_secs: Some(90),
            api_key: None,
            clear_key: false,
        })
        .unwrap();
    assert!(
        !saved_cross_origin.has_key,
        "跨源切换模型服务商且未提供新 Key 时必须清空旧 Key，防止旧凭据外泄给新主机"
    );
    assert_eq!(saved_cross_origin.preset_id, "glm");
    assert_eq!(saved_cross_origin.model, "glm-5.3-flash");

    // 显式写入新厂商 Key 后生效
    let saved2 = service
        .save_model_settings(ModelSaveInput {
            preset_id: Some("glm".into()),
            base_url: "https://open.bigmodel.cn/api/paas/v4".into(),
            model: "glm-5.3-flash".into(),
            thinking: Some("disabled".into()),
            timeout_secs: Some(90),
            api_key: Some("glm-secret-456".into()),
            clear_key: false,
        })
        .unwrap();
    assert!(saved2.has_key);

    // 设置表里不应出现 Key 明文
    let conn = Connection::open(data_dir.join("dingtalkmate.db")).unwrap();
    let raw: String = conn
        .query_row(
            "SELECT value FROM settings WHERE key = 'model'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!raw.contains("sk-secret-123"));
    assert!(!raw.contains("glm-secret-456"));
    assert!(raw.contains("glm-5.3-flash"));
    drop(conn);

    // 新实例仍能读到 Key
    let service2 = Service::new(&data_dir, "test").unwrap();
    assert!(service2.model_info().has_key);

    // 清除 Key
    let cleared = service2
        .save_model_settings(ModelSaveInput {
            preset_id: Some("glm".into()),
            base_url: "https://open.bigmodel.cn/api/paas/v4".into(),
            model: "glm-5.3-flash".into(),
            thinking: None,
            timeout_secs: None,
            api_key: None,
            clear_key: true,
        })
        .unwrap();
    assert!(!cleared.has_key);
}

#[test]
fn service_pauses_until_projects_and_ai_are_ready() {
    let root = tempfile::tempdir().unwrap();
    let account_dir = create_account(root.path());
    let data_dir = root.path().join("app-data");
    let service = Service::new(&data_dir, "test").unwrap();
    service
        .save_settings(Settings {
            dingtalk_dir: account_dir.to_string_lossy().to_string(),
            uid: MY_UID.to_string(),
            ..Settings::default()
        })
        .unwrap();

    // 未配置 AI 时：即使无项目也保持暂停监听，不读取聊天记录、不建任务、不推进游标
    let _ = service.poll_source(true).unwrap();
    let boot = service.bootstrap().unwrap();
    assert!(boot.source.paused);
    assert!(boot.todos.is_empty());
    assert!(boot.cursor_ms.is_none());
    assert!(boot.source.pause_reason.unwrap().contains("任务识别"));

    // 只添加项目但仍未配置 AI：依然暂停
    service
        .save_project(ProjectInput {
            id: None,
            name: "电商订单服务".into(),
            aliases: vec!["shop".into()],
            path: "D:/repo/shop".into(),
            notes: String::new(),
        })
        .unwrap();
    let _ = service.poll_source(true).unwrap();
    let boot = service.bootstrap().unwrap();
    assert!(boot.source.paused);
    assert!(boot.todos.is_empty());
    assert!(boot.cursor_ms.is_none());

    // 配置好 AI（本地兼容服务）后自动恢复监听并回补最近 1 小时消息
    let mock_url = start_mock_llm_server();
    configure_mock_model(&service, &mock_url);
    service.poll_source(true).unwrap();
    let boot = service.bootstrap().unwrap();
    assert!(!boot.source.paused);
    assert!(!boot.todos.is_empty());
}

#[test]
fn service_coalesces_bursts_filters_outbound_replies_and_respects_closed_cooldown() {
    let root = tempfile::tempdir().unwrap();
    let account_dir = root.path().join("burst_test_v3");
    fs::create_dir_all(account_dir.join("DBFiles")).unwrap();
    let user_config = format!("{{\"salt\":\"{SALT}\"}}");
    fs::write(
        account_dir.join("user_config"),
        base64::engine::general_purpose::STANDARD.encode(user_config),
    )
    .unwrap();

    let plain_path = root.path().join("plain.db");
    let write_encrypted = |plain_path: &Path, account_dir: &Path| {
        let plain = fs::read(plain_path).unwrap();
        let key = crypto::derive_key_v3(&MY_UID.to_string(), SALT);
        let encrypted = encrypt_pages(&plain, &key);
        fs::write(account_dir.join("DBFiles").join("dingtalk.db"), encrypted).unwrap();
    };

    let now = now_ms();
    // 构造距当前 5 分钟前的消息，确保超过 10s 静默期可立即合批落库
    let t0 = now - 5 * 60 * 1000;

    {
        let conn = Connection::open(&plain_path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE tbconversation (
              cid TEXT, type INTEGER, title TEXT, memberCount INTEGER, createAt INTEGER, lastModify INTEGER,
              unreadCount INTEGER, top INTEGER, ownerId INTEGER, isNotification INTEGER, extension TEXT, status INTEGER
            );
            CREATE TABLE tbuser_profile_v2 (uid INTEGER, nick TEXT, realName TEXT, userType INTEGER);
            CREATE TABLE tbuser_group_nick (cid TEXT, uid INTEGER, groupNick TEXT);
            CREATE TABLE tbmsg_000 (
              mid INTEGER, cid TEXT, senderId INTEGER, createdAt INTEGER, contentType INTEGER, content TEXT,
              recallStatus INTEGER, atIds TEXT, attachments TEXT, creatorType INTEGER
            );
            "#,
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tbuser_profile_v2 VALUES (1000, 'me', '我自己', 0), (2000, 'zs', '张三', 0), (2001, 'ls', '李四', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tbconversation VALUES ('1000:2000', 1, '', 0, 0, ?1, 0, 0, 0, 0, '', 1)",
            params![t0],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tbconversation VALUES ('1000:2001', 1, '', 0, 0, ?1, 0, 0, 0, 0, '', 1)",
            params![t0],
        )
        .unwrap();

        // 场景 1：张三在单聊里 6 秒内连发 3 条碎片消息 → 应合批为 1 个任务
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (101, '1000:2000', 2000, ?1, 1, '{\"text\":\"在吗\"}', 0, '{}', '[]', 0)",
            params![t0],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (102, '1000:2000', 2000, ?1, 1, '{\"text\":\"华东 2.4 下单接口报 500 了\"}', 0, '{}', '[]', 0)",
            params![t0 + 3_000],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (103, '1000:2000', 2000, ?1, 1, '{\"text\":\"帮看下是不是空指针 bug\"}', 0, '{}', '[]', 0)",
            params![t0 + 6_000],
        )
        .unwrap();

        // 场景 2：我方主动向李四发起单聊，李四普通回复 → 不应创建任务
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (201, '1000:2001', 1000, ?1, 1, '{\"text\":\"2.4 发版了吗？\"}', 0, '{}', '[]', 0)",
            params![t0 + 10_000],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (202, '1000:2001', 2001, ?1, 1, '{\"text\":\"发完了，刚上生产\"}', 0, '{}', '[]', 0)",
            params![t0 + 25_000],
        )
        .unwrap();
    }
    write_encrypted(&plain_path, &account_dir);

    let data_dir = root.path().join("app-data");
    let mock_url = start_mock_llm_server();
    let service = Service::new(&data_dir, "test").unwrap();
    configure_mock_model(&service, &mock_url);
    service
        .save_settings(Settings {
            dingtalk_dir: account_dir.to_string_lossy().to_string(),
            uid: MY_UID.to_string(),
            ..Settings::default()
        })
        .unwrap();
    let shop = service
        .save_project(ProjectInput {
            id: None,
            name: "电商订单服务".into(),
            aliases: vec!["oms".into()],
            path: "D:/repo/shop".into(),
            notes: String::new(),
        })
        .unwrap();
    service
        .save_binding(BindingInput {
            id: None,
            source: Some(DEFAULT_DINGTALK_SOURCE_ID.into()),
            kind: "direct".into(),
            target_id: "2000".into(),
            target_name: "张三".into(),
            project_ids: vec![shop.id.clone()],
            trigger_mode: None,
            hint: String::new(),
            enabled: true,
        })
        .unwrap();

    {
        let conn = Connection::open(data_dir.join("dingtalkmate.db")).unwrap();
        conn.execute(
            "INSERT INTO meta (key, value) VALUES ('cursor_ms:dingtalk:main', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![(t0 - 1000).to_string()],
        )
        .unwrap();
    }

    assert!(service.poll_source(true).unwrap());
    let todos = service.list_todos().unwrap();
    // 张三 3 条连发合并为 1 个任务；李四对我方提问的普通回复被过滤
    assert_eq!(todos.len(), 1);
    assert_eq!(todos[0].cid, "1000:2000");
    assert!(todos[0].content.contains("下单接口报 500"));
    assert!(todos[0].content.contains("空指针"));
    // 校验 task_messages 首条仅保存原始首条文本，不重复拼接整批内容
    assert_eq!(todos[0].messages.len(), 3);
    assert_eq!(todos[0].messages[0].content, "在吗");
    assert_eq!(todos[0].messages[1].content, "华东 2.4 下单接口报 500 了");
    assert_eq!(todos[0].messages[2].content, "帮看下是不是空指针 bug");

    // 场景 3：将张三的任务标记完成后，对方发收尾确认「好的我试下」→ 静默挂入已完成任务，不新建任务
    let done_todo = service
        .complete_todo(&todos[0].id, Some("已定位".into()))
        .unwrap();
    assert_eq!(done_todo.status, "done");

    {
        let conn = Connection::open(&plain_path).unwrap();
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (104, '1000:2000', 2000, ?1, 1, '{\"text\":\"好的我试下\"}', 0, '{}', '[]', 0)",
            params![done_todo.updated_at + 1_000],
        )
        .unwrap();
    }
    write_encrypted(&plain_path, &account_dir);

    let changed = service.poll_source(true).unwrap();
    assert!(!changed);
    let todos_after = service.list_todos().unwrap();
    assert_eq!(todos_after.len(), 1);
    assert_eq!(todos_after[0].status, "done");
    assert_eq!(todos_after[0].messages.len(), 4);
}

#[test]
fn service_defers_quiet_window_binds_quote_mid_and_blocks_voided_cooldown() {
    let root = tempfile::tempdir().unwrap();
    let account_dir = root.path().join("debounce_quote_void_v3");
    fs::create_dir_all(account_dir.join("DBFiles")).unwrap();
    let user_config = format!("{{\"salt\":\"{SALT}\"}}");
    fs::write(
        account_dir.join("user_config"),
        base64::engine::general_purpose::STANDARD.encode(user_config),
    )
    .unwrap();

    let plain_path = root.path().join("plain.db");
    let write_encrypted = |plain_path: &Path, account_dir: &Path| {
        let plain = fs::read(plain_path).unwrap();
        let key = crypto::derive_key_v3(&MY_UID.to_string(), SALT);
        let encrypted = encrypt_pages(&plain, &key);
        fs::write(account_dir.join("DBFiles").join("dingtalk.db"), encrypted).unwrap();
    };

    let fresh_ts = now_ms();
    {
        let conn = Connection::open(&plain_path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE tbconversation (
              cid TEXT, type INTEGER, title TEXT, memberCount INTEGER, createAt INTEGER, lastModify INTEGER,
              unreadCount INTEGER, top INTEGER, ownerId INTEGER, isNotification INTEGER, extension TEXT, status INTEGER
            );
            CREATE TABLE tbuser_profile_v2 (uid INTEGER, nick TEXT, realName TEXT, userType INTEGER);
            CREATE TABLE tbuser_group_nick (cid TEXT, uid INTEGER, groupNick TEXT);
            CREATE TABLE tbmsg_000 (
              mid INTEGER, cid TEXT, senderId INTEGER, createdAt INTEGER, contentType INTEGER, content TEXT,
              recallStatus INTEGER, atIds TEXT, attachments TEXT, creatorType INTEGER
            );
            "#,
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tbuser_profile_v2 VALUES (1000, 'me', '我自己', 0), (2000, 'zs', '张三', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tbconversation VALUES ('1000:2000', 1, '', 0, 0, ?1, 0, 0, 0, 0, '', 1)",
            params![fresh_ts],
        )
        .unwrap();
        // 刚发出的新消息（落在 10s 静默期内）
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (301, '1000:2000', 2000, ?1, 1, '{\"text\":\"华东下单接口报 500，帮忙排查下 bug\"}', 0, '{}', '[]', 0)",
            params![fresh_ts],
        )
        .unwrap();
    }
    write_encrypted(&plain_path, &account_dir);

    let data_dir = root.path().join("app-data");
    let mock_url = start_mock_llm_server();
    let service = Service::new(&data_dir, "test").unwrap();
    configure_mock_model(&service, &mock_url);
    service
        .save_settings(Settings {
            dingtalk_dir: account_dir.to_string_lossy().to_string(),
            uid: MY_UID.to_string(),
            ..Settings::default()
        })
        .unwrap();
    let shop = service
        .save_project(ProjectInput {
            id: None,
            name: "电商订单服务".into(),
            aliases: vec!["oms".into()],
            path: "D:/repo/shop".into(),
            notes: String::new(),
        })
        .unwrap();
    service
        .save_binding(BindingInput {
            id: None,
            source: Some(DEFAULT_DINGTALK_SOURCE_ID.into()),
            kind: "direct".into(),
            target_id: "2000".into(),
            target_name: "张三".into(),
            project_ids: vec![shop.id.clone()],
            trigger_mode: None,
            hint: String::new(),
            enabled: true,
        })
        .unwrap();

    {
        let conn = Connection::open(data_dir.join("dingtalkmate.db")).unwrap();
        conn.execute(
            "INSERT INTO meta (key, value) VALUES ('cursor_ms:dingtalk:main', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![(fresh_ts - 1_000).to_string()],
        )
        .unwrap();
    }

    // 1) 非强制轮询：落在 10s 静默期内应延迟处理，且不持久化 source_fingerprint
    assert!(!service.poll_source(false).unwrap());
    assert!(service.list_todos().unwrap().is_empty());
    {
        let conn = Connection::open(data_dir.join("dingtalkmate.db")).unwrap();
        let fp_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM meta WHERE key = 'source_fingerprint:dingtalk:main'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(fp_count, 0, "存在延迟批次时不应持久化 source_fingerprint");
    }

    // 模拟重启后强制同步刷出该批次，并正常落库指纹
    let service2 = Service::new(&data_dir, "test").unwrap();
    assert!(service2.poll_source(true).unwrap());
    let todos = service2.list_todos().unwrap();
    assert_eq!(todos.len(), 1);
    {
        let conn = Connection::open(data_dir.join("dingtalkmate.db")).unwrap();
        let fp_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM meta WHERE key = 'source_fingerprint:dingtalk:main'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(fp_count, 1);
    }

    // 2) 引用回复强绑定（quoteMsgId 位于非首个 attachment 中）→ 直接归并到原任务
    {
        let conn = Connection::open(&plain_path).unwrap();
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (302, '1000:2000', 2000, ?1, 3100, ?2, 0, '{}', '[]', 0)",
            params![
                fresh_ts + 2_000,
                "{\"text\":\"补充日志：空指针发生在第 84 行\",\"attachments\":[{\"extension\":{\"foo\":\"bar\"}},{\"extension\":{\"quoteMsgId\":\"301\"}}]}"
            ],
        )
        .unwrap();
    }
    write_encrypted(&plain_path, &account_dir);

    assert!(service2.poll_source(true).unwrap());
    let todos_quoted = service2.list_todos().unwrap();
    assert_eq!(todos_quoted.len(), 1);
    assert_eq!(todos_quoted[0].messages.len(), 2);
    assert!(todos_quoted[0].messages[1].content.contains("第 84 行"));

    // 3) 作废任务后，同人 15 分钟内继续发言 → 命中 voided 冷却窗，不新建任务
    let voided = service2.void_todo(&todos_quoted[0].id).unwrap();
    assert_eq!(voided.status, "voided");

    {
        let conn = Connection::open(&plain_path).unwrap();
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (303, '1000:2000', 2000, ?1, 1, '{\"text\":\"那我先不改了，回头再看\"}', 0, '{}', '[]', 0)",
            params![voided.updated_at + 1_000],
        )
        .unwrap();
    }
    write_encrypted(&plain_path, &account_dir);

    assert!(!service2.poll_source(true).unwrap());
    let todos_voided = service2.list_todos().unwrap();
    assert_eq!(todos_voided.len(), 1);
    assert_eq!(todos_voided[0].status, "voided");
}

#[test]
fn audit_records_and_exports_interleaved_markdown_with_post_done_replies() {
    let text_content = |s: &str| serde_json::json!({ "text": s }).to_string();
    let write_encrypted = |plain_path: &Path, account_dir: &Path| {
        let plain = fs::read(plain_path).unwrap();
        let key = crypto::derive_key_v3(&MY_UID.to_string(), SALT);
        let encrypted = encrypt_pages(&plain, &key);
        fs::write(account_dir.join("DBFiles").join("dingtalk.db"), encrypted).unwrap();
    };
    let root = tempfile::tempdir().unwrap();
    let account_dir = root.path().join("acc_audit_v3");
    fs::create_dir_all(account_dir.join("DBFiles")).unwrap();
    let user_config = format!("{{\"salt\":\"{SALT}\"}}");
    fs::write(
        account_dir.join("user_config"),
        base64::engine::general_purpose::STANDARD.encode(user_config),
    )
    .unwrap();

    let now = now_ms();
    let t0 = now - 300_000;
    let plain_path = root.path().join("plain_audit.db");
    {
        let conn = Connection::open(&plain_path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE tbuser_profile_v2 (uid INTEGER, nick TEXT, realName TEXT, userType INTEGER);
            CREATE TABLE tbuser_group_nick (cid TEXT, uid INTEGER, groupNick TEXT);
            CREATE TABLE tbconversation (
              cid TEXT, type INTEGER, title TEXT, memberCount INTEGER,
              createAt INTEGER, lastModify INTEGER, unreadCount INTEGER,
              top INTEGER, ownerId INTEGER, isNotification INTEGER, extension TEXT, status INTEGER
            );
            CREATE TABLE tbmsg_000 (
              mid INTEGER, cid TEXT, senderId INTEGER, createdAt INTEGER, contentType INTEGER,
              content TEXT, recallStatus INTEGER, atIds TEXT, attachments TEXT, creatorType INTEGER
            );
            "#,
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tbuser_profile_v2 VALUES (1000, '我自己', '林工', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tbuser_profile_v2 VALUES (2000, '老王', '王敏', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tbconversation VALUES ('g_audit', 2, '华东研发支持群', 8, 1, ?1, 0, 0, 1000, 0, '{}', 1)",
            params![now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tbconversation VALUES ('1000:2000', 1, '', 2, 1, ?1, 0, 0, 1000, 0, '{}', 1)",
            params![now],
        )
        .unwrap();
        // 群聊触发前上下文（没 @我）
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (401, 'g_audit', 2000, ?1, 1, ?2, 0, '{}', '[]', 0)",
            params![t0, text_content("大家先看下测试环境订单导入")],
        )
        .unwrap();
        // 群聊 @我 触发任务（同时包含本人 @提及 与相邻手机号，校验脱敏无遗漏）
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (402, 'g_audit', 2000, ?1, 1, ?2, 0, ?3, '[]', 0)",
            params![
                t0 + 5_000,
                text_content("@1000 下单接口报 500 了，联系 13812345678,13912345678"),
                "{\"1000\":\"我自己\"}"
            ],
        )
        .unwrap();
        // 单聊里的寒暄（应命中过滤）
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (403, '1000:2000', 2000, ?1, 1, ?2, 0, '{}', '[]', 0)",
            params![t0 + 8_000, text_content("收到")],
        )
        .unwrap();
    }
    write_encrypted(&plain_path, &account_dir);

    let data_dir = root.path().join("app-data");
    let repo_dir = root.path().join("repo-oms");
    fs::create_dir_all(&repo_dir).unwrap();
    fs::write(repo_dir.join("OrderService.java"), "class OrderService {}").unwrap();

    let service = Service::new(&data_dir, "0.3.0").unwrap();
    // 默认关闭诊断审计
    assert!(!service.current_settings().audit_enabled);
    service
        .save_settings(Settings {
            dingtalk_dir: account_dir.to_string_lossy().to_string(),
            uid: MY_UID.to_string(),
            audit_enabled: true,
            ..Settings::default()
        })
        .unwrap();
    let mock_base_url = start_mock_llm_server();
    service
        .save_model_settings(ModelSaveInput {
            preset_id: Some("compatible".into()),
            base_url: mock_base_url,
            model: "mock-audit-model".into(),
            thinking: Some("default".into()),
            timeout_secs: Some(30),
            api_key: Some("sk-secret-test-key-123456".into()),
            clear_key: false,
        })
        .unwrap();
    let proj = service
        .save_project(ProjectInput {
            id: None,
            name: "OMS订单中台".into(),
            aliases: vec!["oms".into()],
            path: repo_dir.to_string_lossy().to_string(),
            notes: String::new(),
        })
        .unwrap();
    service
        .save_binding(BindingInput {
            id: None,
            source: Some(DEFAULT_DINGTALK_SOURCE_ID.into()),
            kind: "group".into(),
            target_id: "g_audit".into(),
            target_name: "华东研发支持群".into(),
            project_ids: vec![proj.id.clone()],
            trigger_mode: None,
            hint: String::new(),
            enabled: true,
        })
        .unwrap();

    assert!(service.poll_source(true).unwrap());
    assert!(service.run_one_detection().unwrap());

    let stats = service.audit_stats().unwrap();
    assert!(stats.triage_log_count >= 2, "应记录分诊与过滤流水");
    assert_eq!(stats.detection_run_count, 1, "应记录 1 次 AI 分析快照");

    let todos = service.list_todos().unwrap();
    let bug_todo = todos.iter().find(|t| t.cid == "g_audit").unwrap();
    // 人工改写草稿并标记完成
    let done = service
        .complete_todo(&bug_todo.id, Some("我改过的应用内回复草稿".into()))
        .unwrap();
    assert_eq!(done.status, "done");

    // 模拟用户点完「任务完成」之后，才去钉钉里发出的实际回复（不会进 task_messages，但导出必须带出！）
    {
        let conn = Connection::open(&plain_path).unwrap();
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (404, 'g_audit', 1000, ?1, 1, ?2, 0, '{}', '[]', 0)",
            params![
                done.updated_at + 10_000,
                text_content("这是我点完任务完成后在钉钉里实际发给对方的回复")
            ],
        )
        .unwrap();
    }
    write_encrypted(&plain_path, &account_dir);

    // 1) 扫描近 30 天活跃会话（同时包含群聊和单聊）
    let active_convs = service.list_audit_conversations(30, false).unwrap();
    assert_eq!(active_convs.len(), 2);
    let g_conv = active_convs.iter().find(|c| c.cid == "g_audit").unwrap();
    assert_eq!(g_conv.message_count, 3);
    assert_eq!(g_conv.my_message_count, 1);
    assert_eq!(g_conv.todo_count, 1);
    assert_eq!(g_conv.bound_project_names, vec!["OMS订单中台".to_string()]);

    // 2) 批量导出近 30 天（开启脱敏，默认保留项目名）
    let exported = service
        .export_audit_markdown(&AuditExportInput {
            cids: vec!["g_audit".into(), "1000:2000".into()],
            targets: vec![],
            days: 30,
            redact: true,
            redact_projects: false,
            include_bots: false,
            compact: false,
        })
        .unwrap();
    assert_eq!(exported.conversation_count, 2);
    assert_eq!(exported.message_count, 4);
    assert_eq!(exported.detection_run_count, 1);
    // 脱敏校验：群名、本人与对方人名、相邻手机号、项目本地绝对路径、API Key 都不应泄露
    assert!(!exported.markdown.contains("华东研发支持群"));
    assert!(!exported.markdown.contains("王敏"));
    assert!(!exported.markdown.contains("老王"));
    assert!(!exported.markdown.contains("林工"));
    assert!(!exported.markdown.contains("我自己"));
    assert!(!exported.markdown.contains("13812345678"));
    assert!(!exported.markdown.contains("13912345678"));
    assert!(!exported.markdown.contains(&repo_dir.to_string_lossy().to_string()));
    assert!(!exported.markdown.contains("sk-secret-test-key-123456"));
    assert!(exported.markdown.contains("群聊_01"));
    assert!(exported.markdown.contains("@我 下单接口报 500"));
    assert!(exported.markdown.contains("<PHONE>,<PHONE>"));
    assert!(exported.markdown.contains("OMS订单中台"));
    // 核心全链路内容校验：触发前聊天 + AI 触发分诊 + AI 分析原版回复 + 应用内改后草稿 + 任务完成后实际钉钉回复
    assert!(exported.markdown.contains("大家先看下测试环境订单导入"));
    assert!(exported.markdown.contains("[AI 触发 / 分诊]"));
    assert!(exported.markdown.contains("[AI 分析 #1]"));
    assert!(exported.markdown.contains("3500 tokens"));
    assert!(exported.markdown.contains("累计 Token 用量："));
    assert!(exported.markdown.contains("AI 自动生成的回复（原版）"));
    assert!(exported.markdown.contains("已定位原因，稍后补上判空修复。"));
    assert!(exported.markdown.contains("应用内人工修改后的草稿"));
    assert!(exported.markdown.contains("我改过的应用内回复草稿"));
    assert!(exported.markdown.contains("这是我点完任务完成后在钉钉里实际发给对方的回复"));

    // 3) 单任务导出
    let todo_export = service
        .export_todo_audit_markdown(&AuditTodoExportInput {
            todo_id: bug_todo.id.clone(),
            redact: true,
            redact_projects: true,
        })
        .unwrap();
    assert!(!todo_export.markdown.contains("OMS订单中台"));
    assert!(todo_export.markdown.contains("项目_01"));
    assert!(todo_export.markdown.contains("任务后你的钉钉实际回复"));
    assert!(todo_export.markdown.contains("这是我点完任务完成后在钉钉里实际发给对方的回复"));

    // 4) 清空审计日志 & 验证无明文快照残留
    service.clear_audit_logs().unwrap();
    let cleared = service.audit_stats().unwrap();
    assert_eq!(cleared.triage_log_count, 0);
    assert_eq!(cleared.detection_run_count, 0);

    for sub in [data_dir.join("snapshots"), data_dir.join("snapshots").join("audit")] {
        if sub.exists() {
            let leftovers: Vec<_> = fs::read_dir(&sub)
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("dingtalk_"))
                .collect();
            assert!(leftovers.is_empty(), "不应遗留任何明文快照：{leftovers:?}");
        }
    }
}

#[test]
fn followup_during_detecting_cancels_stale_run_keeps_pending_and_reruns() {
    use std::sync::{Arc, mpsc};
    use std::time::{Duration, Instant};

    let text_content = |s: &str| serde_json::json!({ "text": s }).to_string();
    let write_encrypted = |plain_path: &Path, account_dir: &Path| {
        let plain = fs::read(plain_path).unwrap();
        let key = crypto::derive_key_v3(&MY_UID.to_string(), SALT);
        let encrypted = encrypt_pages(&plain, &key);
        fs::write(account_dir.join("DBFiles").join("dingtalk.db"), encrypted).unwrap();
    };

    let (entered_tx, entered_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Arc::new(std::sync::Mutex::new(release_rx));

    // 本地阻塞型 mock LLM：
    // - 首次分析（尚无追问内容）通知 entered_tx 后阻塞等待，验证追问到达时会主动打断；
    // - 归并追问后的二次分析立即返回带追问证据的结论。
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let release_for_srv = release_rx.clone();
    thread::spawn(move || {
        for incoming in listener.incoming() {
            let Ok(mut stream) = incoming else {
                break;
            };
            let entered_tx = entered_tx.clone();
            let release_rx = release_for_srv.clone();
            thread::spawn(move || {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut req = Vec::new();
                let mut buf = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                while let Ok(n) = stream.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    req.extend_from_slice(&buf[..n]);
                    if header_end.is_none()
                        && let Some(pos) = req.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let headers = String::from_utf8_lossy(&req[..pos]);
                        for line in headers.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && req.len() >= end + content_len
                    {
                        break;
                    }
                }
                let body_bytes = header_end.map(|e| &req[e..]).unwrap_or(&[]);
                let body_text = String::from_utf8_lossy(body_bytes);
                let parsed: serde_json::Value =
                    serde_json::from_slice(body_bytes).unwrap_or(serde_json::Value::Null);
                let is_detection = parsed.get("tools").is_some();
                let (status, body) = if !is_detection {
                    (
                        "400 Bad Request",
                        r#"{"error":{"message":"fallback to heuristic"}}"#.to_string(),
                    )
                } else if !body_text.contains("补充报错堆栈") {
                    let _ = entered_tx.send(());
                    if let Ok(rx) = release_rx.lock() {
                        let _ = rx.recv_timeout(Duration::from_secs(8));
                    }
                    (
                        "200 OK",
                        r###"{"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"## 定位结论\n- 旧结果\n## 建议回复\n旧回复"}}]}"###
                            .to_string(),
                    )
                } else {
                    (
                        "200 OK",
                        r###"{"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"## 定位结论\n- 已结合补充报错堆栈定位到 NullPointerException。\n## 建议回复\n已结合新堆栈定位到空指针问题，马上修复。"}}]}"###
                            .to_string(),
                    )
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            });
        }
    });

    let root = tempfile::tempdir().unwrap();
    let account_dir = root.path().join("followup_cancel_v3");
    fs::create_dir_all(account_dir.join("DBFiles")).unwrap();
    let user_config = format!("{{\"salt\":\"{SALT}\"}}");
    fs::write(
        account_dir.join("user_config"),
        base64::engine::general_purpose::STANDARD.encode(user_config),
    )
    .unwrap();

    let now = now_ms();
    let t0 = now - 60_000;
    let plain_path = root.path().join("plain_followup.db");
    {
        let conn = Connection::open(&plain_path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE tbconversation (
              cid TEXT, type INTEGER, title TEXT, memberCount INTEGER, createAt INTEGER, lastModify INTEGER,
              unreadCount INTEGER, top INTEGER, ownerId INTEGER, isNotification INTEGER, extension TEXT, status INTEGER
            );
            CREATE TABLE tbuser_profile_v2 (uid INTEGER, nick TEXT, realName TEXT, userType INTEGER);
            CREATE TABLE tbuser_group_nick (cid TEXT, uid INTEGER, groupNick TEXT);
            CREATE TABLE tbmsg_000 (
              mid INTEGER, cid TEXT, senderId INTEGER, createdAt INTEGER, contentType INTEGER, content TEXT,
              recallStatus INTEGER, atIds TEXT, attachments TEXT, creatorType INTEGER
            );
            "#,
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tbuser_profile_v2 VALUES (1000, 'me', '我自己', 0), (2000, 'zs', '张三', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tbconversation VALUES ('1000:2000', 1, '', 2, 1, ?1, 0, 0, 1000, 0, '{}', 1)",
            params![now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (501, '1000:2000', 2000, ?1, 1, ?2, 0, '{}', '[]', 0)",
            params![t0, text_content("订单结算接口刚才报错了，帮看下")],
        )
        .unwrap();
    }
    write_encrypted(&plain_path, &account_dir);

    let data_dir = root.path().join("app-data");
    let repo_dir = root.path().join("repo-order");
    fs::create_dir_all(&repo_dir).unwrap();
    fs::write(repo_dir.join("OrderService.java"), "class OrderService {}").unwrap();

    let service = Arc::new(Service::new(&data_dir, "0.3.0").unwrap());
    service
        .save_settings(Settings {
            dingtalk_dir: account_dir.to_string_lossy().to_string(),
            uid: MY_UID.to_string(),
            audit_enabled: true,
            ..Settings::default()
        })
        .unwrap();
    service
        .save_model_settings(ModelSaveInput {
            preset_id: Some("compatible".into()),
            base_url: format!("http://{addr}/v1"),
            model: "mock-model".into(),
            thinking: Some("default".into()),
            timeout_secs: Some(15),
            api_key: None,
            clear_key: false,
        })
        .unwrap();
    let proj = service
        .save_project(ProjectInput {
            id: None,
            name: "订单系统".into(),
            aliases: vec!["order".into()],
            path: repo_dir.to_string_lossy().to_string(),
            notes: String::new(),
        })
        .unwrap();
    service
        .save_binding(BindingInput {
            id: None,
            source: Some(DEFAULT_DINGTALK_SOURCE_ID.into()),
            kind: "direct".into(),
            target_id: "2000".into(),
            target_name: "张三".into(),
            project_ids: vec![proj.id],
            trigger_mode: None,
            hint: String::new(),
            enabled: true,
        })
        .unwrap();

    assert!(service.poll_source(true).unwrap());
    let initial = service.list_todos().unwrap();
    assert_eq!(initial.len(), 1);
    assert_eq!(initial[0].status, "pending");
    let todo_id = initial[0].id.clone();

    // 后台线程启动首次分析，阻塞在 mock LLM 请求中
    let svc_for_detect = service.clone();
    let detect_handle = thread::spawn(move || svc_for_detect.run_one_detection().unwrap());
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("首次分析应进入 LLM 请求");

    // 正在 detecting 期间，同人发送一条新追问并触发采集归并
    {
        let conn = Connection::open(&plain_path).unwrap();
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (502, '1000:2000', 2000, ?1, 1, ?2, 0, '{}', '[]', 0)",
            params![
                t0 + 20_000,
                text_content("补充报错堆栈：NullPointerException at OrderService.java:42")
            ],
        )
        .unwrap();
    }
    write_encrypted(&plain_path, &account_dir);

    let cancel_started = Instant::now();
    assert!(service.poll_source(true).unwrap());

    // 旧分析应被追问取消信号迅速打断，而非卡满 8 秒等待超时
    assert!(detect_handle.join().unwrap());
    assert!(
        cancel_started.elapsed() < Duration::from_secs(4),
        "追问归并后应尽快取消旧分析"
    );
    let _ = release_tx.send(());

    // 关键断言：旧分析取消收尾不应把已重入队的任务误置为 stopped，状态必须保持 pending
    let after_cancel = service.list_todos().unwrap();
    assert_eq!(after_cancel.len(), 1);
    assert_eq!(after_cancel[0].id, todo_id);
    assert_eq!(after_cancel[0].status, "pending");
    assert_eq!(after_cancel[0].messages.len(), 2);

    // 审计日志应明确记录追问归并打断原因，区别于手动停止
    let audit_after_cancel = service
        .export_todo_audit_markdown(&AuditTodoExportInput {
            todo_id: todo_id.clone(),
            redact: false,
            redact_projects: false,
        })
        .unwrap();
    assert!(audit_after_cancel.markdown.contains("因新追问消息归并重新分析"));
    assert!(!audit_after_cancel.markdown.contains("已停止分析"));

    // 紧接着重跑分析：带着合并后的追问消息完成并进入 reviewing
    assert!(service.run_one_detection().unwrap());
    let after_rerun = service.list_todos().unwrap();
    assert_eq!(after_rerun[0].status, "reviewing");
    assert!(
        after_rerun[0]
            .report_md
            .as_deref()
            .unwrap_or("")
            .contains("NullPointerException")
    );
}

#[test]
fn followup_during_deep_detection_steers_in_place_without_cancel() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    };
    use std::time::Duration;

    let text_content = |s: &str| serde_json::json!({ "text": s }).to_string();
    let write_encrypted = |plain_path: &Path, account_dir: &Path| {
        let plain = fs::read(plain_path).unwrap();
        let key = crypto::derive_key_v3(&MY_UID.to_string(), SALT);
        let encrypted = encrypt_pages(&plain, &key);
        fs::write(account_dir.join("DBFiles").join("dingtalk.db"), encrypted).unwrap();
    };

    let (round2_tx, round2_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Arc::new(std::sync::Mutex::new(release_rx));
    let detect_calls = Arc::new(AtomicUsize::new(0));
    let detect_calls_srv = detect_calls.clone();

    // 本地 mock LLM：
    // - Round 1：返回 list_dir tool_call（推进 rounds_completed >= 1）
    // - Round 2：通知 round2_tx 并等待主线程注入新追问，随后返回初步结论；
    //   run_detection_with_steer 应在落库前拦截并把注入追问喂给 Round 3，全程不取消不重跑！
    // - Round 3：收到包含新追问内容的上下文，返回最终结论。
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let release_for_srv = release_rx.clone();
    thread::spawn(move || {
        for incoming in listener.incoming() {
            let Ok(mut stream) = incoming else {
                break;
            };
            let round2_tx = round2_tx.clone();
            let release_rx = release_for_srv.clone();
            let calls = detect_calls_srv.clone();
            thread::spawn(move || {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut req = Vec::new();
                let mut buf = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                while let Ok(n) = stream.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    req.extend_from_slice(&buf[..n]);
                    if header_end.is_none()
                        && let Some(pos) = req.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let headers = String::from_utf8_lossy(&req[..pos]);
                        for line in headers.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && req.len() >= end + content_len
                    {
                        break;
                    }
                }
                let body_bytes = header_end.map(|e| &req[e..]).unwrap_or(&[]);
                let body_text = String::from_utf8_lossy(body_bytes);
                let parsed: serde_json::Value =
                    serde_json::from_slice(body_bytes).unwrap_or(serde_json::Value::Null);
                let is_detection = parsed.get("tools").is_some();
                let (status, body) = if !is_detection {
                    (
                        "400 Bad Request",
                        r#"{"error":{"message":"fallback to heuristic"}}"#.to_string(),
                    )
                } else {
                    let seq = calls.fetch_add(1, Ordering::SeqCst) + 1;
                    if seq == 1 {
                        (
                            "200 OK",
                            r#"{"choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":"","tool_calls":[{"id":"call_1","type":"function","function":{"name":"list_dir","arguments":"{}"}}]}}],"usage":{"prompt_tokens":1000,"completion_tokens":80,"total_tokens":1080}}"#
                                .to_string(),
                        )
                    } else if seq == 2 {
                        let _ = round2_tx.send(());
                        if let Ok(rx) = release_rx.lock() {
                            let _ = rx.recv_timeout(Duration::from_secs(6));
                        }
                        (
                            "200 OK",
                            r###"{"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"## 定位结论\n- 初步结论\n## 建议回复\n初步回复"}}],"usage":{"prompt_tokens":1200,"completion_tokens":100,"total_tokens":1300}}"###
                                .to_string(),
                        )
                    } else {
                        assert!(
                            body_text.contains("只在 prod 分支复现"),
                            "Round 3 必须收到中途注入的新追问：{body_text}"
                        );
                        (
                            "200 OK",
                            r###"{"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"## 定位结论\n- 已结合中途追问确认仅在 prod 分支复现。\n## 建议回复\n已核实 prod 分支差异，马上补丁修复。"}}],"usage":{"prompt_tokens":1500,"completion_tokens":120,"total_tokens":1620}}"###
                                .to_string(),
                        )
                    }
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            });
        }
    });

    let root = tempfile::tempdir().unwrap();
    let account_dir = root.path().join("followup_steer_v3");
    fs::create_dir_all(account_dir.join("DBFiles")).unwrap();
    let user_config = format!("{{\"salt\":\"{SALT}\"}}");
    fs::write(
        account_dir.join("user_config"),
        base64::engine::general_purpose::STANDARD.encode(user_config),
    )
    .unwrap();

    let now = now_ms();
    let t0 = now - 60_000;
    let plain_path = root.path().join("plain_steer.db");
    {
        let conn = Connection::open(&plain_path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE tbconversation (
              cid TEXT, type INTEGER, title TEXT, memberCount INTEGER, createAt INTEGER, lastModify INTEGER,
              unreadCount INTEGER, top INTEGER, ownerId INTEGER, isNotification INTEGER, extension TEXT, status INTEGER
            );
            CREATE TABLE tbuser_profile_v2 (uid INTEGER, nick TEXT, realName TEXT, userType INTEGER);
            CREATE TABLE tbuser_group_nick (cid TEXT, uid INTEGER, groupNick TEXT);
            CREATE TABLE tbmsg_000 (
              mid INTEGER, cid TEXT, senderId INTEGER, createdAt INTEGER, contentType INTEGER, content TEXT,
              recallStatus INTEGER, atIds TEXT, attachments TEXT, creatorType INTEGER
            );
            "#,
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tbuser_profile_v2 VALUES (1000, 'me', '我自己', 0), (2000, 'zs', '张三', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tbconversation VALUES ('1000:2000', 1, '', 2, 1, ?1, 0, 0, 1000, 0, '{}', 1)",
            params![now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (601, '1000:2000', 2000, ?1, 1, ?2, 0, '{}', '[]', 0)",
            params![t0, text_content("导出报表接口报 500 了，帮排查下")],
        )
        .unwrap();
    }
    write_encrypted(&plain_path, &account_dir);

    let data_dir = root.path().join("app-data");
    let repo_dir = root.path().join("repo-report");
    fs::create_dir_all(&repo_dir).unwrap();
    fs::write(repo_dir.join("ReportService.java"), "class ReportService {}").unwrap();

    let service = Arc::new(Service::new(&data_dir, "0.3.0").unwrap());
    service
        .save_settings(Settings {
            dingtalk_dir: account_dir.to_string_lossy().to_string(),
            uid: MY_UID.to_string(),
            audit_enabled: true,
            ..Settings::default()
        })
        .unwrap();
    service
        .save_model_settings(ModelSaveInput {
            preset_id: Some("compatible".into()),
            base_url: format!("http://{addr}/v1"),
            model: "mock-steer-model".into(),
            thinking: Some("default".into()),
            timeout_secs: Some(15),
            api_key: None,
            clear_key: false,
        })
        .unwrap();
    let proj = service
        .save_project(ProjectInput {
            id: None,
            name: "报表系统".into(),
            aliases: vec!["report".into()],
            path: repo_dir.to_string_lossy().to_string(),
            notes: String::new(),
        })
        .unwrap();
    service
        .save_binding(BindingInput {
            id: None,
            source: Some(DEFAULT_DINGTALK_SOURCE_ID.into()),
            kind: "direct".into(),
            target_id: "2000".into(),
            target_name: "张三".into(),
            project_ids: vec![proj.id],
            trigger_mode: None,
            hint: String::new(),
            enabled: true,
        })
        .unwrap();

    assert!(service.poll_source(true).unwrap());
    let svc_for_detect = service.clone();
    let detect_handle = thread::spawn(move || svc_for_detect.run_one_detection().unwrap());
    round2_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("应已完成第 1 轮并进入第 2 轮");

    // 第 2 轮进行中：对方发补充追问，应走 steer 中途注入而非 cancel + restart
    {
        let conn = Connection::open(&plain_path).unwrap();
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (602, '1000:2000', 2000, ?1, 1, ?2, 0, '{}', '[]', 0)",
            params![t0 + 20_000, text_content("再补个线索：只在 prod 分支复现")],
        )
        .unwrap();
    }
    write_encrypted(&plain_path, &account_dir);
    assert!(service.poll_source(true).unwrap());

    // 放行 Round 2，让 run_detection_with_steer 吸收追问并在同一次运行里完成 Round 3
    let _ = release_tx.send(());
    assert!(detect_handle.join().unwrap());

    let todos = service.list_todos().unwrap();
    assert_eq!(todos.len(), 1);
    assert_eq!(todos[0].status, "reviewing");
    assert_eq!(todos[0].messages.len(), 2);
    assert!(
        todos[0]
            .report_md
            .as_deref()
            .unwrap_or("")
            .contains("prod 分支")
    );
    // 关键验证：全程只产生 1 条 AI 分析运行记录（0 次取消重启）
    assert_eq!(service.audit_stats().unwrap().detection_run_count, 1);
    assert_eq!(detect_calls.load(Ordering::SeqCst), 3);

    // 分析完成进入 reviewing 后，对方发短礼貌确认「好的」→ 静默归并，不重排 pending
    {
        let conn = Connection::open(&plain_path).unwrap();
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (603, '1000:2000', 2000, ?1, 1, ?2, 0, '{}', '[]', 0)",
            params![t0 + 40_000, text_content("好的")],
        )
        .unwrap();
    }
    write_encrypted(&plain_path, &account_dir);
    assert!(!service.poll_source(true).unwrap());
    let after_ack = service.list_todos().unwrap();
    assert_eq!(after_ack[0].status, "reviewing");
    assert_eq!(after_ack[0].messages.len(), 3);
}

#[test]
fn human_takeover_pauses_pending_and_recalled_message_auto_ignores_without_cooldown() {
    let text_content = |s: &str| serde_json::json!({ "text": s }).to_string();
    let write_encrypted = |plain_path: &Path, account_dir: &Path| {
        let plain = fs::read(plain_path).unwrap();
        let key = crypto::derive_key_v3(&MY_UID.to_string(), SALT);
        let encrypted = encrypt_pages(&plain, &key);
        fs::write(account_dir.join("DBFiles").join("dingtalk.db"), encrypted).unwrap();
    };

    let root = tempfile::tempdir().unwrap();
    let account_dir = root.path().join("takeover_recall_v3");
    fs::create_dir_all(account_dir.join("DBFiles")).unwrap();
    let user_config = format!("{{\"salt\":\"{SALT}\"}}");
    fs::write(
        account_dir.join("user_config"),
        base64::engine::general_purpose::STANDARD.encode(user_config),
    )
    .unwrap();

    let now = now_ms();
    let t0 = now - 90_000;
    let plain_path = root.path().join("plain_takeover.db");
    {
        let conn = Connection::open(&plain_path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE tbconversation (
              cid TEXT, type INTEGER, title TEXT, memberCount INTEGER, createAt INTEGER, lastModify INTEGER,
              unreadCount INTEGER, top INTEGER, ownerId INTEGER, isNotification INTEGER, extension TEXT, status INTEGER
            );
            CREATE TABLE tbuser_profile_v2 (uid INTEGER, nick TEXT, realName TEXT, userType INTEGER);
            CREATE TABLE tbuser_group_nick (cid TEXT, uid INTEGER, groupNick TEXT);
            CREATE TABLE tbmsg_000 (
              mid INTEGER, cid TEXT, senderId INTEGER, createdAt INTEGER, contentType INTEGER, content TEXT,
              recallStatus INTEGER, atIds TEXT, attachments TEXT, creatorType INTEGER
            );
            "#,
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tbuser_profile_v2 VALUES (1000, 'me', '我自己', 0), (2000, 'zs', '张三', 0), (2001, 'ls', '李四', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tbconversation VALUES ('1000:2000', 1, '', 2, 1, ?1, 0, 0, 1000, 0, '{}', 1)",
            params![now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tbconversation VALUES ('1000:2001', 1, '', 2, 1, ?1, 0, 0, 1000, 0, '{}', 1)",
            params![now],
        )
        .unwrap();
        // 会话 A（张三）：提出明确问题 → 待办 1
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (701, '1000:2000', 2000, ?1, 1, ?2, 0, '{}', '[]', 0)",
            params![t0, text_content("导出按钮怎么灰了，帮查下代码")],
        )
        .unwrap();
        // 会话 B（李四）：提出明确问题 → 待办 2
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (711, '1000:2001', 2001, ?1, 1, ?2, 0, '{}', '[]', 0)",
            params![t0 + 2_000, text_content("报表接口报 500 了，查下什么原因")],
        )
        .unwrap();
    }
    write_encrypted(&plain_path, &account_dir);

    let data_dir = root.path().join("app-data");
    let repo_dir = root.path().join("repo-takeover");
    fs::create_dir_all(&repo_dir).unwrap();
    let mock_url = start_mock_llm_server();
    let service = Service::new(&data_dir, "0.3.0").unwrap();
    configure_mock_model(&service, &mock_url);
    service
        .save_settings(Settings {
            dingtalk_dir: account_dir.to_string_lossy().to_string(),
            uid: MY_UID.to_string(),
            audit_enabled: true,
            ..Settings::default()
        })
        .unwrap();
    let proj = service
        .save_project(ProjectInput {
            id: None,
            name: "核心业务系统".into(),
            aliases: vec!["core".into()],
            path: repo_dir.to_string_lossy().to_string(),
            notes: String::new(),
        })
        .unwrap();
    service
        .save_binding(BindingInput {
            id: None,
            source: Some(DEFAULT_DINGTALK_SOURCE_ID.into()),
            kind: "direct".into(),
            target_id: "2000".into(),
            target_name: "张三".into(),
            project_ids: vec![proj.id.clone()],
            trigger_mode: None,
            hint: String::new(),
            enabled: true,
        })
        .unwrap();
    service
        .save_binding(BindingInput {
            id: None,
            source: Some(DEFAULT_DINGTALK_SOURCE_ID.into()),
            kind: "direct".into(),
            target_id: "2001".into(),
            target_name: "李四".into(),
            project_ids: vec![proj.id],
            trigger_mode: None,
            hint: String::new(),
            enabled: true,
        })
        .unwrap();

    assert!(service.poll_source(true).unwrap());
    let initial = service.list_todos().unwrap();
    assert_eq!(initial.len(), 2);
    assert!(initial.iter().all(|t| t.status == "pending"));

    // 1) 人工秒回直接解答（会话 A）→ 自动暂停；人工敷衍拖延「我看看」（会话 B）→ 保持 pending
    {
        let conn = Connection::open(&plain_path).unwrap();
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (702, '1000:2000', 1000, ?1, 1, ?2, 0, '{}', '[]', 0)",
            params![
                t0 + 15_000,
                text_content("我刚改好了，是按钮权限码漏配了，刷新一下页面就行")
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (712, '1000:2001', 1000, ?1, 1, ?2, 0, '{}', '[]', 0)",
            params![t0 + 16_000, text_content("我看看")],
        )
        .unwrap();
    }
    write_encrypted(&plain_path, &account_dir);
    assert!(service.poll_source(true).unwrap());

    let after_mine = service.list_todos().unwrap();
    let todo_a = after_mine.iter().find(|t| t.cid == "1000:2000").unwrap();
    let todo_b = after_mine.iter().find(|t| t.cid == "1000:2001").unwrap();
    assert_eq!(todo_a.status, "stopped", "本人已直接给出完整回复应自动暂停分析");
    assert_eq!(todo_b.status, "pending", "「我看看」等拖延话术不应误暂停分析");

    // 2) 会话 B 对方撤回原消息 711 → 自动归入 ignored，且不触发 voided 冷却
    {
        let conn = Connection::open(&plain_path).unwrap();
        conn.execute("UPDATE tbmsg_000 SET recallStatus = 1 WHERE mid = 711", [])
            .unwrap();
    }
    write_encrypted(&plain_path, &account_dir);
    assert!(service.poll_source(true).unwrap());

    let after_recall = service.list_todos().unwrap();
    let recalled_b = after_recall.iter().find(|t| t.id == todo_b.id).unwrap();
    assert_eq!(recalled_b.status, "ignored");
    assert!(recalled_b.routing_reason.contains("撤回"));

    // 3) 撤回后 10 秒内对方重发更正后的提问 → 不受 voided 冷却拦截，正常新建 pending 任务
    {
        let conn = Connection::open(&plain_path).unwrap();
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (713, '1000:2001', 2001, ?1, 1, ?2, 0, '{}', '[]', 0)",
            params![
                t0 + 30_000,
                text_content("刚才发错了，是月结统计报表报 500 了，帮忙查下")
            ],
        )
        .unwrap();
    }
    write_encrypted(&plain_path, &account_dir);
    assert!(service.poll_source(true).unwrap());

    let after_resend = service.list_todos().unwrap();
    let resent_b = after_resend
        .iter()
        .find(|t| t.cid == "1000:2001" && t.status == "pending")
        .expect("撤回后重发的修正消息应正常建新任务");
    assert!(resent_b.content.contains("月结统计报表"));
}

#[test]
fn single_bound_project_preserved_and_compact_audit_export_works() {
    let text_content = |s: &str| serde_json::json!({ "text": s }).to_string();
    let write_encrypted = |plain_path: &Path, account_dir: &Path| {
        let plain = fs::read(plain_path).unwrap();
        let key = crypto::derive_key_v3(&MY_UID.to_string(), SALT);
        let encrypted = encrypt_pages(&plain, &key);
        fs::write(account_dir.join("DBFiles").join("dingtalk.db"), encrypted).unwrap();
    };

    // Mock LLM：分诊故意返回 projectIds=[] + routingMode="unassigned"（复现单绑定会话误丢项目场景）
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        for incoming in listener.incoming() {
            let Ok(mut stream) = incoming else {
                break;
            };
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
            let mut req = Vec::new();
            let mut buf = [0u8; 4096];
            let mut header_end = None;
            let mut content_len = 0usize;
            while let Ok(n) = stream.read(&mut buf) {
                if n == 0 {
                    break;
                }
                req.extend_from_slice(&buf[..n]);
                if header_end.is_none()
                    && let Some(pos) = req.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let headers = String::from_utf8_lossy(&req[..pos]);
                    for line in headers.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                if let Some(end) = header_end
                    && req.len() >= end + content_len
                {
                    break;
                }
            }
            let body_bytes = header_end.map(|e| &req[e..]).unwrap_or(&[]);
            let parsed: serde_json::Value =
                serde_json::from_slice(body_bytes).unwrap_or(serde_json::Value::Null);
            let is_detection = parsed.get("tools").is_some();
            let body = if is_detection {
                r###"{"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"## 定位结论\n- 定位完成。\n## 建议回复\n已核实。"}}]}"###
                    .to_string()
            } else {
                // 校验分诊请求强制关闭了思考模式（本地回环地址由 sanitized 归入 compatible 方言 → reasoning_effort="none"）
                assert_eq!(
                    parsed.get("reasoning_effort").and_then(|v| v.as_str()),
                    Some("none"),
                    "阶段 1 分诊应强制关闭思考模式"
                );
                let decision = serde_json::json!({
                    "action": "create",
                    "targetTaskId": null,
                    "intent": "bug",
                    "title": "表单保存报错",
                    "projectIds": [],
                    "needFallback": false,
                    "contextSummary": "",
                    "routingMode": "unassigned",
                    "routingReason": "消息未显式写项目名"
                });
                serde_json::json!({
                    "choices": [{
                        "finish_reason": "stop",
                        "message": { "role": "assistant", "content": decision.to_string() }
                    }],
                    "usage": { "prompt_tokens": 300, "completion_tokens": 60, "total_tokens": 360 }
                })
                .to_string()
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let root = tempfile::tempdir().unwrap();
    let account_dir = root.path().join("bound_compact_v3");
    fs::create_dir_all(account_dir.join("DBFiles")).unwrap();
    let user_config = format!("{{\"salt\":\"{SALT}\"}}");
    fs::write(
        account_dir.join("user_config"),
        base64::engine::general_purpose::STANDARD.encode(user_config),
    )
    .unwrap();

    let now = now_ms();
    let t_old = now - 5 * 60 * 60 * 1000; // 5 小时前闲聊（超出精简导出 ±15 分钟窗口）
    let t_task = now - 60_000;
    let plain_path = root.path().join("plain_bound.db");
    {
        let conn = Connection::open(&plain_path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE tbconversation (
              cid TEXT, type INTEGER, title TEXT, memberCount INTEGER, createAt INTEGER, lastModify INTEGER,
              unreadCount INTEGER, top INTEGER, ownerId INTEGER, isNotification INTEGER, extension TEXT, status INTEGER
            );
            CREATE TABLE tbuser_profile_v2 (uid INTEGER, nick TEXT, realName TEXT, userType INTEGER);
            CREATE TABLE tbuser_group_nick (cid TEXT, uid INTEGER, groupNick TEXT);
            CREATE TABLE tbmsg_000 (
              mid INTEGER, cid TEXT, senderId INTEGER, createdAt INTEGER, contentType INTEGER, content TEXT,
              recallStatus INTEGER, atIds TEXT, attachments TEXT, creatorType INTEGER
            );
            "#,
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tbuser_profile_v2 VALUES (1000, 'me', '我自己', 0), (2000, 'zs', '张三', 0), (2001, 'ls', '李四', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tbconversation VALUES ('1000:2000', 1, '', 2, 1, ?1, 0, 0, 1000, 0, '{}', 1)",
            params![now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tbconversation VALUES ('g_idle', 2, '纯闲聊静默群', 5, 1, ?1, 0, 0, 1000, 0, '{}', 1)",
            params![now],
        )
        .unwrap();
        // 5 小时前的历史闲聊（仅在非精简导出中可见）
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (801, '1000:2000', 2000, ?1, 1, ?2, 0, '{}', '[]', 0)",
            params![t_old, text_content("很久之前的午饭闲聊")],
        )
        .unwrap();
        // 近期任务消息（未提项目名）
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (802, '1000:2000', 2000, ?1, 1, ?2, 0, '{}', '[]', 0)",
            params![t_task, text_content("这里表单保存直接报错了，帮查下")],
        )
        .unwrap();
        // 纯静默群消息（0 任务、0 分诊）
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (803, 'g_idle', 2001, ?1, 1, ?2, 0, '{}', '[]', 0)",
            params![t_old, text_content("今天天气不错")],
        )
        .unwrap();
    }
    write_encrypted(&plain_path, &account_dir);

    let data_dir = root.path().join("app-data");
    let repo_dir = root.path().join("repo-single");
    fs::create_dir_all(&repo_dir).unwrap();
    let service = Service::new(&data_dir, "0.3.0").unwrap();
    service
        .save_settings(Settings {
            dingtalk_dir: account_dir.to_string_lossy().to_string(),
            uid: MY_UID.to_string(),
            audit_enabled: true,
            ..Settings::default()
        })
        .unwrap();
    service
        .save_model_settings(ModelSaveInput {
            preset_id: Some("deepseek".into()),
            base_url: format!("http://{addr}/v1"),
            model: "deepseek-flash".into(),
            thinking: Some("default".into()),
            timeout_secs: Some(15),
            api_key: Some("sk-test".into()),
            clear_key: false,
        })
        .unwrap();
    let proj = service
        .save_project(ProjectInput {
            id: None,
            name: "单一绑定项目".into(),
            aliases: vec!["single".into()],
            path: repo_dir.to_string_lossy().to_string(),
            notes: String::new(),
        })
        .unwrap();
    service
        .save_binding(BindingInput {
            id: None,
            source: Some(DEFAULT_DINGTALK_SOURCE_ID.into()),
            kind: "direct".into(),
            target_id: "2000".into(),
            target_name: "张三".into(),
            project_ids: vec![proj.id.clone()],
            trigger_mode: None,
            hint: String::new(),
            enabled: true,
        })
        .unwrap();

    assert!(service.poll_source(true).unwrap());
    let todos = service.list_todos().unwrap();
    assert_eq!(todos.len(), 1);
    assert_eq!(
        todos[0].project_ids,
        vec![proj.id],
        "仅绑定单一项目的会话，即使分诊返回空项目也应保留唯一绑定项目"
    );
    assert!(
        todos[0].routing_reason.contains("消息未显式写项目名"),
        "应验证真实走了 AI 分诊而非启发式兜底：{}",
        todos[0].routing_reason
    );
    assert_eq!(todos[0].status, "pending");

    // 精简导出 vs 全量导出对比
    let compact = service
        .export_audit_markdown(&AuditExportInput {
            cids: vec!["1000:2000".into(), "g_idle".into()],
            targets: vec![],
            days: 30,
            redact: false,
            redact_projects: false,
            include_bots: false,
            compact: true,
        })
        .unwrap();
    assert!(compact.markdown.contains("这里表单保存直接报错了"));
    assert!(
        !compact.markdown.contains("很久之前的午饭闲聊"),
        "精简导出应折叠距任务超过 15 分钟的无关消息"
    );
    assert!(
        !compact.markdown.contains("## 会话 2：纯闲聊静默群"),
        "精简导出应跳过 0 任务且 0 分诊的静默会话正文"
    );

    let full = service
        .export_audit_markdown(&AuditExportInput {
            cids: vec!["1000:2000".into(), "g_idle".into()],
            targets: vec![],
            days: 30,
            redact: false,
            redact_projects: false,
            include_bots: false,
            compact: false,
        })
        .unwrap();
    assert!(full.markdown.contains("很久之前的午饭闲聊"));
    assert!(full.markdown.contains("今天天气不错"));

    // 精简模式下单独勾选 1 个 0 任务会话查漏触发时，仍必须完整展示其聊天正文
    let single_idle_compact = service
        .export_audit_markdown(&AuditExportInput {
            cids: vec!["g_idle".into()],
            targets: vec![],
            days: 30,
            redact: false,
            redact_projects: false,
            include_bots: false,
            compact: true,
        })
        .unwrap();
    assert!(
        single_idle_compact.markdown.contains("今天天气不错"),
        "单选 0 任务会话在精简模式下不应清空全部聊天正文"
    );
}

#[test]
fn ai_supervisor_handles_silent_append_steer_and_human_resolved_stop() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    };
    use std::time::{Duration, Instant};

    let text_content = |s: &str| serde_json::json!({ "text": s }).to_string();
    let write_encrypted = |plain_path: &Path, account_dir: &Path| {
        let plain = fs::read(plain_path).unwrap();
        let key = crypto::derive_key_v3(&MY_UID.to_string(), SALT);
        let encrypted = encrypt_pages(&plain, &key);
        fs::write(account_dir.join("DBFiles").join("dingtalk.db"), encrypted).unwrap();
    };

    let (r2_a_tx, r2_a_rx) = mpsc::channel::<()>();
    let (rel_a_tx, rel_a_rx) = mpsc::channel::<()>();
    let rel_a_rx = Arc::new(std::sync::Mutex::new(rel_a_rx));

    let (r1_b_tx, r1_b_rx) = mpsc::channel::<()>();
    let (rel_b_tx, rel_b_rx) = mpsc::channel::<()>();
    let rel_b_rx = Arc::new(std::sync::Mutex::new(rel_b_rx));

    let detect_a_calls = Arc::new(AtomicUsize::new(0));
    let detect_a_calls_srv = detect_a_calls.clone();

    // Mock LLM 同时处理：
    // 1) 独立轻量裁判（system prompt 包含 "轻量裁判"）：
    //    - 对方旁白「不着急，你忙完再看就行」→ append_silent（不动原查询）
    //    - 对方补充「OrderLine表金额精度溢出」→ append_steer（热塞入 Round 3）
    //    - 本人完整答复「按运行部维度聚合的，你在页面切换部门筛选就能看到」→ stop_resolved（立刻停掉 detecting）
    //    - 对方自愈「重启一下已经恢复了不用查了」→ stop_resolved（停掉 pending）
    // 2) Stage 2 深度查询：分别驱动任务 A（验证静默旁白 + steer 热注入）和任务 B（验证本人完整回复触发裁判即时停掉 detecting）。
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let rel_a_srv = rel_a_rx.clone();
    let rel_b_srv = rel_b_rx.clone();
    thread::spawn(move || {
        for incoming in listener.incoming() {
            let Ok(mut stream) = incoming else {
                break;
            };
            let r2_a_tx = r2_a_tx.clone();
            let rel_a_rx = rel_a_srv.clone();
            let r1_b_tx = r1_b_tx.clone();
            let rel_b_rx = rel_b_srv.clone();
            let detect_a_calls = detect_a_calls_srv.clone();
            thread::spawn(move || {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut req = Vec::new();
                let mut buf = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                while let Ok(n) = stream.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    req.extend_from_slice(&buf[..n]);
                    if header_end.is_none()
                        && let Some(pos) = req.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let headers = String::from_utf8_lossy(&req[..pos]);
                        for line in headers.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && req.len() >= end + content_len
                    {
                        break;
                    }
                }
                let body_bytes = header_end.map(|e| &req[e..]).unwrap_or(&[]);
                let body_text = String::from_utf8_lossy(body_bytes);
                let parsed: serde_json::Value =
                    serde_json::from_slice(body_bytes).unwrap_or(serde_json::Value::Null);
                let is_detection = parsed.get("tools").is_some();
                let sys_prompt = parsed
                    .pointer("/messages/0/content")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let user_prompt = parsed
                    .pointer("/messages/1/content")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");

                let (status, body) = if !is_detection && sys_prompt.contains("轻量裁判") {
                    assert_eq!(
                        parsed.get("reasoning_effort").and_then(|v| v.as_str()),
                        Some("none"),
                        "独立轻量裁判应强制关闭思考模式"
                    );
                    let new_msg_part = user_prompt
                        .split("【刚刚收到的新消息】")
                        .nth(1)
                        .unwrap_or(user_prompt);
                    let decision = if new_msg_part.contains("不着急，你忙完再看就行") {
                        serde_json::json!({ "action": "append_silent", "reason": "仅礼貌催促旁白，无新线索" })
                    } else if new_msg_part.contains("OrderLine表金额精度溢出") {
                        serde_json::json!({ "action": "append_steer", "reason": "补充具体报错表与精度线索" })
                    } else if new_msg_part.contains("按运行部维度聚合") {
                        serde_json::json!({ "action": "stop_resolved", "reason": "本人已直接给出完整解答" })
                    } else if new_msg_part.contains("已经恢复了不用查了") {
                        serde_json::json!({ "action": "stop_resolved", "reason": "对方确认已自行恢复" })
                    } else {
                        serde_json::json!({ "action": "append_silent", "reason": "默认静默" })
                    };
                    (
                        "200 OK",
                        serde_json::json!({
                            "choices": [{
                                "finish_reason": "stop",
                                "message": { "role": "assistant", "content": decision.to_string() }
                            }],
                            "usage": { "prompt_tokens": 220, "completion_tokens": 30, "total_tokens": 250 }
                        })
                        .to_string(),
                    )
                } else if !is_detection {
                    (
                        "400 Bad Request",
                        r#"{"error":{"message":"fallback to heuristic"}}"#.to_string(),
                    )
                } else if body_text.contains("结算单金额算错") {
                    let seq = detect_a_calls.fetch_add(1, Ordering::SeqCst) + 1;
                    if seq == 1 {
                        (
                            "200 OK",
                            r#"{"choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":"","tool_calls":[{"id":"c1","type":"function","function":{"name":"list_dir","arguments":"{}"}}]}}],"usage":{"prompt_tokens":800,"completion_tokens":60,"total_tokens":860}}"#
                                .to_string(),
                        )
                    } else if seq == 2 {
                        let _ = r2_a_tx.send(());
                        if let Ok(rx) = rel_a_rx.lock() {
                            let _ = rx.recv_timeout(Duration::from_secs(8));
                        }
                        (
                            "200 OK",
                            r###"{"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"## 定位结论\n- 初步结论\n## 建议回复\n初步回复"}}],"usage":{"prompt_tokens":1000,"completion_tokens":80,"total_tokens":1080}}"###
                                .to_string(),
                        )
                    } else {
                        assert!(
                            body_text.contains("OrderLine表金额精度溢出"),
                            "Round 3 必须收到裁判放行注入的新线索：{body_text}"
                        );
                        assert!(
                            !body_text.contains("不着急，你忙完再看就行"),
                            "被裁判判为 append_silent 的旁白绝不应塞入原查询上下文：{body_text}"
                        );
                        (
                            "200 OK",
                            r###"{"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"## 定位结论\n- 已结合 OrderLine表金额精度溢出 完成定位。\n## 建议回复\n已定位 OrderLine 精度问题，马上修复。"}}],"usage":{"prompt_tokens":1100,"completion_tokens":90,"total_tokens":1190}}"###
                                .to_string(),
                        )
                    }
                } else {
                    // 任务 B：阻塞等待本人发完整答复触发裁判 stop_resolved 立即打断
                    let _ = r1_b_tx.send(());
                    if let Ok(rx) = rel_b_rx.lock() {
                        let _ = rx.recv_timeout(Duration::from_secs(8));
                    }
                    (
                        "200 OK",
                        r###"{"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"## 定位结论\n- 不应到达\n## 建议回复\n不应到达"}}]}"###
                            .to_string(),
                    )
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            });
        }
    });

    let root = tempfile::tempdir().unwrap();
    let account_dir = root.path().join("supervisor_e2e_v3");
    fs::create_dir_all(account_dir.join("DBFiles")).unwrap();
    let user_config = format!("{{\"salt\":\"{SALT}\"}}");
    fs::write(
        account_dir.join("user_config"),
        base64::engine::general_purpose::STANDARD.encode(user_config),
    )
    .unwrap();

    let now = now_ms();
    let t0 = now - 120_000;
    let plain_path = root.path().join("plain_sup.db");
    {
        let conn = Connection::open(&plain_path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE tbconversation (
              cid TEXT, type INTEGER, title TEXT, memberCount INTEGER, createAt INTEGER, lastModify INTEGER,
              unreadCount INTEGER, top INTEGER, ownerId INTEGER, isNotification INTEGER, extension TEXT, status INTEGER
            );
            CREATE TABLE tbuser_profile_v2 (uid INTEGER, nick TEXT, realName TEXT, userType INTEGER);
            CREATE TABLE tbuser_group_nick (cid TEXT, uid INTEGER, groupNick TEXT);
            CREATE TABLE tbmsg_000 (
              mid INTEGER, cid TEXT, senderId INTEGER, createdAt INTEGER, contentType INTEGER, content TEXT,
              recallStatus INTEGER, atIds TEXT, attachments TEXT, creatorType INTEGER
            );
            "#,
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tbuser_profile_v2 VALUES (1000, 'me', '我自己', 0), (2000, 'zs', '张三', 0), (2001, 'ls', '李四', 0), (2002, 'ww', '王五', 0)",
            [],
        )
        .unwrap();
        for cid in ["1000:2000", "1000:2001", "1000:2002"] {
            conn.execute(
                "INSERT INTO tbconversation VALUES (?1, 1, '', 2, 1, ?2, 0, 0, 1000, 0, '{}', 1)",
                params![cid, now],
            )
            .unwrap();
        }
        // 任务 A（张三）：最早，先进入 detecting
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (901, '1000:2000', 2000, ?1, 1, ?2, 0, '{}', '[]', 0)",
            params![t0, text_content("结算单金额算错了，帮忙排查一下代码")],
        )
        .unwrap();
    }
    write_encrypted(&plain_path, &account_dir);

    let data_dir = root.path().join("app-data");
    let repo_dir = root.path().join("repo-sup");
    fs::create_dir_all(&repo_dir).unwrap();
    fs::write(repo_dir.join("OrderLine.java"), "class OrderLine {}").unwrap();

    let service = Arc::new(Service::new(&data_dir, "0.3.0").unwrap());
    service
        .save_settings(Settings {
            dingtalk_dir: account_dir.to_string_lossy().to_string(),
            uid: MY_UID.to_string(),
            audit_enabled: true,
            ..Settings::default()
        })
        .unwrap();
    service
        .save_model_settings(ModelSaveInput {
            preset_id: Some("deepseek".into()),
            base_url: format!("http://{addr}/v1"),
            model: "deepseek-flash".into(),
            thinking: Some("default".into()),
            timeout_secs: Some(15),
            api_key: Some("sk-test".into()),
            clear_key: false,
        })
        .unwrap();
    let proj = service
        .save_project(ProjectInput {
            id: None,
            name: "结算中台".into(),
            aliases: vec!["order".into()],
            path: repo_dir.to_string_lossy().to_string(),
            notes: String::new(),
        })
        .unwrap();
    for (uid, name) in [("2000", "张三"), ("2001", "李四"), ("2002", "王五")] {
        service
            .save_binding(BindingInput {
                id: None,
                source: Some(DEFAULT_DINGTALK_SOURCE_ID.into()),
                kind: "direct".into(),
                target_id: uid.into(),
                target_name: name.into(),
                project_ids: vec![proj.id.clone()],
                trigger_mode: None,
                hint: String::new(),
                enabled: true,
            })
            .unwrap();
    }

    // 1) 启动任务 A 深度查询，进入 Round 2
    assert!(service.poll_source(true).unwrap());
    let svc_a = service.clone();
    let handle_a = thread::spawn(move || svc_a.run_one_detection().unwrap());
    r2_a_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("任务 A 应进入第 2 轮");

    // 1a) 对方发无新线索的长旁白 → 独立轻量裁判判 append_silent：仅记入对话流，不动原查询
    {
        let conn = Connection::open(&plain_path).unwrap();
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (902, '1000:2000', 2000, ?1, 1, ?2, 0, '{}', '[]', 0)",
            params![t0 + 10_000, text_content("不着急，你忙完再看就行")],
        )
        .unwrap();
    }
    write_encrypted(&plain_path, &account_dir);
    assert!(!service.poll_source(true).unwrap());

    // 1b) 对方发实质新线索 → 独立轻量裁判判 append_steer：热注入当前进程
    {
        let conn = Connection::open(&plain_path).unwrap();
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (903, '1000:2000', 2000, ?1, 1, ?2, 0, '{}', '[]', 0)",
            params![t0 + 20_000, text_content("补充报错：OrderLine表金额精度溢出")],
        )
        .unwrap();
    }
    write_encrypted(&plain_path, &account_dir);
    assert!(service.poll_source(true).unwrap());

    let _ = rel_a_tx.send(());
    assert!(handle_a.join().unwrap());
    let todo_a = service
        .list_todos()
        .unwrap()
        .into_iter()
        .find(|t| t.cid == "1000:2000")
        .unwrap();
    assert_eq!(todo_a.status, "reviewing");
    assert_eq!(todo_a.messages.len(), 3, "旁白与新线索都应保留在任务对话流中");
    assert!(
        todo_a
            .report_md
            .as_deref()
            .unwrap_or("")
            .contains("OrderLine表金额精度溢出")
    );
    assert_eq!(detect_a_calls.load(Ordering::SeqCst), 3);

    // 2) 任务 B（李四）进入 detecting 后，本人发出一条完整专业答复（无固定「改好了」关键词）→
    //    独立轻量裁判判 stop_resolved，立刻取消并停止正在运行的 detecting！
    {
        let conn = Connection::open(&plain_path).unwrap();
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (911, '1000:2001', 2001, ?1, 1, ?2, 0, '{}', '[]', 0)",
            params![t0 + 30_000, text_content("库存报表按什么维度汇总的，查下代码")],
        )
        .unwrap();
    }
    write_encrypted(&plain_path, &account_dir);
    assert!(service.poll_source(true).unwrap());

    let svc_b = service.clone();
    let handle_b = thread::spawn(move || svc_b.run_one_detection().unwrap());
    r1_b_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("任务 B 应进入 detecting");

    {
        let conn = Connection::open(&plain_path).unwrap();
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (912, '1000:2001', 1000, ?1, 1, ?2, 0, '{}', '[]', 0)",
            params![
                t0 + 40_000,
                text_content("这个字段是按运行部维度聚合的，你在页面切换部门筛选就能看到")
            ],
        )
        .unwrap();
    }
    write_encrypted(&plain_path, &account_dir);
    let stop_started = Instant::now();
    assert!(service.poll_source(true).unwrap());
    assert!(handle_b.join().unwrap());
    assert!(
        stop_started.elapsed() < Duration::from_secs(4),
        "轻量裁判判 stop_resolved 后应迅速中止正在跑的 detecting"
    );
    let _ = rel_b_tx.send(());

    let todo_b = service
        .list_todos()
        .unwrap()
        .into_iter()
        .find(|t| t.cid == "1000:2001")
        .unwrap();
    assert_eq!(todo_b.status, "stopped");
    assert!(todo_b.routing_reason.contains("本人已直接给出完整解答"));

    // 3) 任务 C（王五）处于 pending 时，对方自己表示「重启一下已经恢复了不用查了」→
    //    独立轻量裁判判 stop_resolved，自动停掉 pending 任务
    {
        let conn = Connection::open(&plain_path).unwrap();
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (921, '1000:2002', 2002, ?1, 1, ?2, 0, '{}', '[]', 0)",
            params![t0 + 50_000, text_content("登录接口一直报 502，帮看下什么情况")],
        )
        .unwrap();
    }
    write_encrypted(&plain_path, &account_dir);
    assert!(service.poll_source(true).unwrap());
    {
        let conn = Connection::open(&plain_path).unwrap();
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (922, '1000:2002', 2002, ?1, 1, ?2, 0, '{}', '[]', 0)",
            params![
                t0 + 60_000,
                text_content("没事了刚才看错了，重启一下已经恢复了不用查了")
            ],
        )
        .unwrap();
    }
    write_encrypted(&plain_path, &account_dir);
    assert!(service.poll_source(true).unwrap());
    let todo_c = service
        .list_todos()
        .unwrap()
        .into_iter()
        .find(|t| t.cid == "1000:2002")
        .unwrap();
    assert_eq!(todo_c.status, "stopped");
    assert!(todo_c.routing_reason.contains("对方确认已自行恢复"));

    // 校验审计报告完整输出 ai_supervisor 与 append_silent / stop_resolved 统计
    let exported = service
        .export_audit_markdown(&AuditExportInput {
            cids: vec!["1000:2000".into(), "1000:2001".into(), "1000:2002".into()],
            targets: vec![],
            days: 30,
            redact: false,
            redact_projects: false,
            include_bots: false,
            compact: false,
        })
        .unwrap();
    assert!(exported.markdown.contains("ai_supervisor="));
    assert!(exported.markdown.contains("append_silent="));
    assert!(exported.markdown.contains("stop_resolved="));
    assert!(exported.markdown.contains("静默记入对话流（不动查询）"));
    assert!(exported.markdown.contains("判定已解决并停止后台查询"));
}

#[test]
fn snapshot_decrypts_encrypted_wal_frames_end_to_end() {
    let root = tempfile::tempdir().unwrap();
    let account_dir = root.path().join("wal_acc_v3");
    fs::create_dir_all(account_dir.join("DBFiles")).unwrap();
    fs::write(
        account_dir.join("user_config"),
        base64::engine::general_purpose::STANDARD.encode(format!("{{\"salt\":\"{SALT}\"}}")),
    )
    .unwrap();

    let plain_path = root.path().join("plain_wal.db");
    let t0 = now_ms() - 60_000;
    {
        let conn = Connection::open(&plain_path).unwrap();
        conn.execute_batch(
            r#"
            PRAGMA page_size = 4096;
            PRAGMA journal_mode = WAL;
            PRAGMA wal_autocheckpoint = 0;
            CREATE TABLE tbconversation (
              cid TEXT, type INTEGER, title TEXT, memberCount INTEGER, createAt INTEGER, lastModify INTEGER,
              unreadCount INTEGER, top INTEGER, ownerId INTEGER, isNotification INTEGER, extension TEXT, status INTEGER
            );
            CREATE TABLE tbuser_profile_v2 (uid INTEGER, nick TEXT, realName TEXT, userType INTEGER);
            CREATE TABLE tbuser_group_nick (cid TEXT, uid INTEGER, groupNick TEXT);
            CREATE TABLE tbmsg_000 (
              mid INTEGER, cid TEXT, senderId INTEGER, createdAt INTEGER, contentType INTEGER, content TEXT,
              recallStatus INTEGER, atIds TEXT, attachments TEXT, creatorType INTEGER
            );
            "#,
        )
        .unwrap();
        // 先 checkpoint 基表结构到主库，再禁用 autocheckpoint 写入只存在于 WAL 的消息
        let _: (i64, i64, i64) = conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap();
        conn.execute(
            "INSERT INTO tbuser_profile_v2 VALUES (1000, 'me', '我自己', 0), (2000, 'zs', '张三', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tbconversation VALUES ('g_wal', 0, 'WAL验证群', 3, 0, ?1, 0, 0, 1000, 0, '', 1)",
            params![t0 + 5_000],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (501, 'g_wal', 2000, ?1, 1, '{\"text\":\"仅存在于WAL帧中的核心消息\"}', 0, '{}', '[]', 0)",
            params![t0 + 5_000],
        )
        .unwrap();

        // 在保持 conn 打开（不触发关闭时自动 checkpoint）的前提下拷贝主库与 WAL 文件
        let main_plain = fs::read(&plain_path).unwrap();
        let wal_plain = fs::read(root.path().join("plain_wal.db-wal")).unwrap();
        assert!(
            wal_plain.len() >= 32 + 24 + 4096,
            "测试前置条件：plain_wal.db-wal 必须包含至少 1 个有效 WAL 帧"
        );

        let key = crypto::derive_key_v3(&MY_UID.to_string(), SALT);
        let main_enc = encrypt_pages(&main_plain, &key);
        let mut wal_enc = wal_plain.clone();
        // 加密 WAL 每帧 4096 字节页负载（保留 32B WAL 头 + 每帧 24B 帧头明文）
        let frame_stride = 24 + 4096;
        let cipher = aes::Aes128::new(GenericArray::from_slice(&key));
        let mut off = 32;
        while off + frame_stride <= wal_enc.len() {
            let page = &mut wal_enc[off + 24..off + frame_stride];
            for chunk in page.as_chunks_mut::<16>().0 {
                cipher.encrypt_block(GenericArray::from_mut_slice(chunk));
            }
            off += frame_stride;
        }
        fs::write(account_dir.join("DBFiles").join("dingtalk.db"), main_enc).unwrap();
        fs::write(account_dir.join("DBFiles").join("dingtalk.db-wal"), wal_enc).unwrap();
    }

    let snap_dir = root.path().join("snaps");
    let info = build_snapshot(&account_dir, &MY_UID.to_string(), &snap_dir)
        .expect("含真实加密 WAL 帧时 build_snapshot（PRAGMA wal_checkpoint(RESTART)）必须成功合入");
    let snap = Snapshot::open(&info.path, MY_UID).unwrap();
    let msgs = snap.fetch_messages(t0).unwrap();
    assert_eq!(msgs.len(), 1);
    assert!(
        msgs[0].text.contains("仅存在于WAL帧中的核心消息"),
        "快照必须完整合入加密 WAL 中的新消息：{:?}",
        msgs
    );
}

#[test]
fn bootstrap_auto_detects_dingtalk_account_and_manual_refresh_syncs_conversations_while_paused() {
    let root = tempfile::tempdir().unwrap();
    let auto_uid = "12345678";
    let account_dir = root.path().join("autodetect_v3");
    fs::create_dir_all(account_dir.join("DBFiles")).unwrap();
    fs::create_dir_all(root.path().join("log")).unwrap();
    fs::write(
        root.path().join("log").join("cef_debug.log"),
        format!("[info] login ok real_uid={auto_uid} env=prod\n"),
    )
    .unwrap();
    fs::write(
        account_dir.join("user_config"),
        base64::engine::general_purpose::STANDARD.encode(format!("{{\"salt\":\"{SALT}\"}}")),
    )
    .unwrap();

    let plain_path = root.path().join("auto_plain.db");
    let t0 = now_ms() - 60_000;
    {
        let conn = Connection::open(&plain_path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE tbconversation (
              cid TEXT, type INTEGER, title TEXT, memberCount INTEGER, createAt INTEGER, lastModify INTEGER,
              unreadCount INTEGER, top INTEGER, ownerId INTEGER, isNotification INTEGER, extension TEXT, status INTEGER
            );
            CREATE TABLE tbuser_profile_v2 (uid INTEGER, nick TEXT, realName TEXT, userType INTEGER);
            CREATE TABLE tbuser_group_nick (cid TEXT, uid INTEGER, groupNick TEXT);
            CREATE TABLE tbmsg_000 (
              mid INTEGER, cid TEXT, senderId INTEGER, createdAt INTEGER, contentType INTEGER, content TEXT,
              recallStatus INTEGER, atIds TEXT, attachments TEXT, creatorType INTEGER
            );
            "#,
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tbuser_profile_v2 VALUES (12345678, 'me', '我自己', 0), (20000001, 'zs', '张三', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tbconversation VALUES ('g_auto', 0, '自动识别测试群', 6, 0, ?1, 0, 0, 12345678, 0, '', 1)",
            params![t0],
        )
        .unwrap();
        // 写入一条可触发待办的真实 @我 消息，确保下方「暂停态不建待办」断言具备真实消息样本覆盖
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (9001, 'g_auto', 20000001, ?1, 1, '{\"text\":\"@我自己 下单接口报错帮忙查一下\"}', 0, '{\"12345678\":\"我自己\"}', '[]', 0)",
            params![now_ms() - 30_000],
        )
        .unwrap();
    }
    let plain = fs::read(&plain_path).unwrap();
    let key = crypto::derive_key_v3(auto_uid, SALT);
    fs::write(account_dir.join("DBFiles").join("dingtalk.db"), encrypt_pages(&plain, &key))
        .unwrap();

    let data_dir = root.path().join("app-data");
    let service = Service::new(&data_dir, "test").unwrap();
    service
        .save_settings(Settings {
            dingtalk_dir: account_dir.to_string_lossy().to_string(),
            uid: String::new(),
            ..Settings::default()
        })
        .unwrap();

    // 1) 未配置项目、未配置模型、未手动填 UID：bootstrap 应自动从日志识别 UID 并校验派生密钥，且持久化缓存
    let boot0 = service.bootstrap().unwrap();
    assert!(
        boot0.source.configured,
        "启动探测应自动识别本机钉钉账号并标记 configured=true"
    );
    assert_eq!(boot0.source.uid.as_deref(), Some(auto_uid));
    assert!(boot0.conversations.is_empty());

    // 2) 未配置项目和模型时：手动同步应拉取会话目录供会话关联选群，但保持暂停监听、不建任务、不推进游标
    let st = service.refresh_source_manual().unwrap();
    assert!(st.paused, "未配项目/模型时手动拉取会话目录后仍应保持暂停监听态");
    assert_eq!(st.conversation_count, 1, "应同步出钉钉会话目录");

    let boot1 = service.bootstrap().unwrap();
    assert!(boot1.source.paused);
    assert_eq!(boot1.conversations.len(), 1);
    assert_eq!(boot1.conversations[0].title, "自动识别测试群");
    assert!(
        boot1.todos.is_empty(),
        "即使库里已有 @我 提问，暂停监听态手动拉会话目录绝不得建待办"
    );
    assert!(boot1.cursor_ms.is_none(), "暂停监听态不得推进消息游标");

    // 3) 切换为无效钉钉目录后：configured 应回落为 false，旧 dir/version/uid 清空，且手动同步报错
    service
        .save_settings(Settings {
            dingtalk_dir: root.path().join("missing_dir_v3").to_string_lossy().to_string(),
            uid: String::new(),
            ..Settings::default()
        })
        .unwrap();
    let boot_bad = service.bootstrap().unwrap();
    assert!(!boot_bad.source.configured);
    assert!(boot_bad.source.dir.is_none());
    assert!(boot_bad.source.version.is_none());
    assert!(boot_bad.source.uid.is_none());
    assert!(service.refresh_source_manual().is_err());

    // 4) 切回有效目录并配齐项目与模型，先将游标推进到最新（模拟无新消息）-> 从暂停恢复时 poll_source 必须返回 Ok(true) 以通知前端刷新
    service
        .save_settings(Settings {
            dingtalk_dir: account_dir.to_string_lossy().to_string(),
            uid: String::new(),
            ..Settings::default()
        })
        .unwrap();
    let repo_dir = root.path().join("repo-auto");
    fs::create_dir_all(&repo_dir).unwrap();
    service
        .save_project(ProjectInput {
            id: None,
            name: "自动测试项目".into(),
            aliases: vec![],
            path: repo_dir.to_string_lossy().to_string(),
            notes: String::new(),
        })
        .unwrap();
    let mock_url = start_mock_llm_server();
    configure_mock_model(&service, &mock_url);
    let _ = service.reset_cursor().unwrap();
    assert!(
        service.poll_source(false).unwrap(),
        "从暂停态恢复监听即使无新消息也应返回 Ok(true) 以推送前端刷新状态"
    );
    let resumed_st = service.source_status();
    assert!(!resumed_st.paused);
    assert!(resumed_st.ok);
}
