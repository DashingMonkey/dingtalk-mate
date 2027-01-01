//! P4 契约测试与模拟器就绪测试：
//! 1. `ChatSource` 契约测试集（同一套断言覆盖 `FakeSource`、`PushInboxSource`，启用 `source-dingtalk` 时同步覆盖 `DingTalkSource`）
//! 2. `Service::with_deps` + `FakeSource` + `VirtualClock` + `MockLlmProvider` / `RecordReplayProvider` 全链路确定性测试
//!    （零真实 HTTP、零真实 sleep、多数据源同 ID 共存与隔离、提示词平台名注入、推送源 TTL 清理）

use std::{
    fs,
    path::Path,
    sync::{Arc, Mutex},
};

use dingtalk_mate_core::{
    AuditExportInput, AuditExportTarget, AuditTodoExportInput, BindingInput, BuiltinEngine,
    ChatConversation, ChatMessage, ChatSource, Clock, ConvKind, DEFAULT_DINGTALK_SOURCE_ID,
    Mentions, MockLlmProvider, MsgRef, ProjectInput, RecordReplayProvider, SelfIdentity, Service,
    Settings, SourceConfig, SourceHub, TokenUsage, VirtualClock,
    inference::provider::ChatReply,
    sources::{FakeSource, PushInboxConfig, PushInboxSource},
    store::AppStore,
};
use serde_json::{Value, json};

fn mk_msg(
    source: &str,
    conv_id: &str,
    msg_id: &str,
    sender_id: &str,
    sender_name: &str,
    created_at: i64,
    text: &str,
) -> ChatMessage {
    ChatMessage {
        msg_ref: MsgRef::new(source, conv_id, msg_id),
        sender_id: sender_id.into(),
        sender_name: sender_name.into(),
        sender_is_bot: false,
        created_at,
        text: text.into(),
        reply_body: text.into(),
        quote: None,
        images: Vec::new(),
        mentions: Mentions::default(),
        is_mine: false,
        is_system: false,
        merge_bucket: 0,
    }
}

/// 统一契约测试断言：所有 `ChatSource` 实现必须满足相同的数据读取、排序、边界、撤回与图片 Fail-Closed 语义。
#[allow(clippy::too_many_arguments)]
fn assert_chat_source_contract(
    source: &dyn ChatSource,
    conv_id: &str,
    active_msg_ids: (&str, &str),
    recalled_msg_id: &str,
    t0: i64,
    expected_ok_img: &Path,
    outside_img: &Path,
    escape_symlink: Option<&Path>,
) {
    let (meta, fp) = source.inspect_fingerprint().unwrap();
    assert!(meta.configured);
    assert!(fp.is_some());

    let sess = source.open().unwrap();
    assert!(!sess.me().id.is_empty(), "me().id 不应为空");
    let convs = sess.conversations().unwrap();
    assert!(
        convs.iter().any(|c| c.conv_id == conv_id),
        "会话列表应包含 {conv_id}"
    );
    assert!(sess.conversation(conv_id).unwrap().is_some());

    // 1) fetch_since 单调升序、排除已撤回消息、遵守 limit
    let all = sess.fetch_since(t0, 100).unwrap();
    assert_eq!(all.len(), 2, "撤回消息不应出现在 fetch_since 结果中");
    assert_eq!(all[0].msg_id(), active_msg_ids.0);
    assert_eq!(all[1].msg_id(), active_msg_ids.1);
    assert!(all[0].created_at <= all[1].created_at);

    let limited = sess.fetch_since(t0, 1).unwrap();
    assert_eq!(limited.len(), 1);
    assert_eq!(limited[0].msg_id(), active_msg_ids.0);

    let tail = sess.fetch_since(all[1].created_at, 100).unwrap();
    assert_eq!(tail.len(), 1);
    assert_eq!(tail[0].msg_id(), active_msg_ids.1);

    // 2) history 边界与 limit 截取最新 N 条
    let hist_all = sess.history(conv_id, t0, t0 + 60_000, 10).unwrap();
    assert_eq!(hist_all.len(), 2);
    let hist_one = sess.history(conv_id, t0, t0 + 60_000, 1).unwrap();
    assert_eq!(hist_one.len(), 1);
    assert_eq!(hist_one[0].msg_id(), active_msg_ids.1);

    // 3) recent_before 仅返回不晚于截止时间的非系统消息
    let before = sess
        .recent_before(conv_id, all[1].created_at - 1, 60_000, 10)
        .unwrap();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].msg_id(), active_msg_ids.0);

    // 4) recalled 精确返回已撤回的 MsgRef
    if source.capabilities().recall_lookup {
        let probe = vec![
            MsgRef::new(source.id(), conv_id, active_msg_ids.0),
            MsgRef::new(source.id(), conv_id, recalled_msg_id),
        ];
        let recalled = sess.recalled(&probe).unwrap();
        assert!(recalled.contains(&MsgRef::new(source.id(), conv_id, recalled_msg_id)));
        assert!(!recalled.contains(&MsgRef::new(source.id(), conv_id, active_msg_ids.0)));
    }

    // 5) Fail-Closed 图片白名单（统一规范化路径避免 macOS /var 与 /private/var 假阳性）：
    //    - 白名单内的合法图片必须被返回；
    //    - 白名单外图片及指向白名单外的符号链接必须被拒绝。
    let ok_canon = fs::canonicalize(expected_ok_img)
        .unwrap()
        .to_string_lossy()
        .to_string();
    let outside_raw = outside_img.to_string_lossy().to_string();
    let outside_canon = fs::canonicalize(outside_img)
        .unwrap()
        .to_string_lossy()
        .to_string();
    let symlink_raw = escape_symlink.map(|p| p.to_string_lossy().to_string());
    assert!(
        all[0].images.iter().any(|p| p == &ok_canon),
        "白名单内的合法图片应被保留（expected={ok_canon}, actual={:?}）",
        all[0].images
    );
    for m in &all {
        assert!(
            !m.images.iter().any(|p| p == &outside_raw
                || p == &outside_canon
                || symlink_raw.as_deref() == Some(p.as_str())),
            "白名单外图片或越狱符号链接绝不应出现在归一化消息中：{:?}",
            m.images
        );
    }

    // 6) 审计统计与批量导出区间查询
    let active_convs = sess.active_conversations_since(t0, false).unwrap();
    assert!(active_convs.iter().any(|c| c.conv_id == conv_id));
    let by_conv = sess
        .messages_for_convs_in_range(&[conv_id.to_string()], t0, t0 + 60_000)
        .unwrap();
    assert_eq!(by_conv.get(conv_id).map(Vec::len), Some(2));
}

#[test]
fn chat_source_contract_holds_for_fake_and_push_inbox() {
    let dir = tempfile::tempdir().unwrap();
    let allowed_dir = dir.path().join("media");
    let outside_dir = dir.path().join("outside");
    fs::create_dir_all(&allowed_dir).unwrap();
    fs::create_dir_all(&outside_dir).unwrap();
    let ok_img = allowed_dir.join("ok.png");
    let bad_img = outside_dir.join("secret.png");
    fs::write(&ok_img, b"\x89PNG\r\n\x1a\n1234").unwrap();
    fs::write(&bad_img, b"\x89PNG\r\n\x1a\n5678").unwrap();
    #[cfg(unix)]
    let escape_link = {
        let p = allowed_dir.join("escape_link.png");
        std::os::unix::fs::symlink(&bad_img, &p).unwrap();
        Some(p)
    };
    #[cfg(not(unix))]
    let escape_link: Option<std::path::PathBuf> = None;

    let t0 = 1_700_000_000_000i64;
    let clock = Arc::new(VirtualClock::new(t0));

    // 1) FakeSource
    let fake = FakeSource::new(
        "sim:wechat",
        "wechat",
        "微信",
        SelfIdentity {
            id: "wxid_me".into(),
            names: vec!["我".into()],
        },
    )
    .with_allowed_image_roots(vec![allowed_dir.clone()]);
    fake.add_conversation(ChatConversation {
        source: "sim:wechat".into(),
        conv_id: "room@chatroom".into(),
        kind: ConvKind::Group,
        title: "微信测试群".into(),
        nick_name: String::new(),
        peer_id: String::new(),
        member_count: 5,
        last_active: t0,
        is_bot: false,
    });
    let mut m1 = mk_msg("sim:wechat", "room@chatroom", "wx_1", "wxid_a", "张三", t0 + 1_000, "第一条");
    m1.images = vec![
        ok_img.to_string_lossy().to_string(),
        bad_img.to_string_lossy().to_string(),
    ];
    if let Some(ref sym) = escape_link {
        m1.images.push(sym.to_string_lossy().to_string());
    }
    let m2 = mk_msg("sim:wechat", "room@chatroom", "wx_2", "wxid_a", "张三", t0 + 5_000, "第二条");
    let m3 = mk_msg("sim:wechat", "room@chatroom", "wx_3", "wxid_a", "张三", t0 + 8_000, "待撤回");
    fake.push_message(m1.clone());
    fake.push_message(m2.clone());
    fake.push_message(m3.clone());
    fake.recall("room@chatroom", "wx_3");

    assert_chat_source_contract(
        &fake,
        "room@chatroom",
        ("wx_1", "wx_2"),
        "wx_3",
        t0,
        &ok_img,
        &bad_img,
        escape_link.as_deref(),
    );

    // 2) PushInboxSource
    let db = dir.path().join("push.db");
    let _store = AppStore::open_with_clock(&db, clock.clone()).unwrap();
    let push = PushInboxSource::new(
        db,
        PushInboxConfig {
            id: "wechat:push".into(),
            platform: "wechat".into(),
            platform_label: "微信".into(),
            self_identity: SelfIdentity {
                id: "wxid_me".into(),
                names: vec!["我".into()],
            },
            allowed_image_roots: vec![allowed_dir],
        },
        clock,
    );
    push.push_message(m1, ConvKind::Group, "微信测试群", "")
        .unwrap();
    push.push_message(m2, ConvKind::Group, "微信测试群", "")
        .unwrap();
    push.push_message(m3, ConvKind::Group, "微信测试群", "")
        .unwrap();
    push.mark_recalled("room@chatroom", "wx_3").unwrap();

    assert_chat_source_contract(
        &push,
        "room@chatroom",
        ("wx_1", "wx_2"),
        "wx_3",
        t0,
        &ok_img,
        &bad_img,
        escape_link.as_deref(),
    );
}

#[cfg(feature = "source-dingtalk")]
#[test]
fn chat_source_contract_holds_for_dingtalk_source() {
    use aes::cipher::{BlockEncrypt, KeyInit, generic_array::GenericArray};
    use base64::Engine as _;
    use dingtalk_mate_core::dingtalk::{DingTalkConfig, DingTalkSource, crypto};
    use rusqlite::{Connection, params};

    let dir = tempfile::tempdir().unwrap();
    let account_dir = dir.path().join("contract_acc_v3");
    let image_dir = account_dir.join("ImageFiles");
    fs::create_dir_all(account_dir.join("DBFiles")).unwrap();
    fs::create_dir_all(&image_dir).unwrap();
    let salt = "contract-salt";
    let my_uid = 1000i64;
    fs::write(
        account_dir.join("user_config"),
        base64::engine::general_purpose::STANDARD.encode(format!("{{\"salt\":\"{salt}\"}}")),
    )
    .unwrap();

    let ok_img = image_dir.join("ok.png");
    let outside_img = dir.path().join("outside.png");
    fs::write(&ok_img, b"\x89PNG\r\n\x1a\n1234").unwrap();
    fs::write(&outside_img, b"\x89PNG\r\n\x1a\n0000").unwrap();
    #[cfg(unix)]
    let escape_link = {
        let p = image_dir.join("escape_link.png");
        std::os::unix::fs::symlink(&outside_img, &p).unwrap();
        Some(p)
    };
    #[cfg(not(unix))]
    let escape_link: Option<std::path::PathBuf> = None;

    let t0 = 1_700_000_000_000i64;
    let plain_path = dir.path().join("plain.db");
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
            CREATE TABLE im_image_info (mid INTEGER, url TEXT, local_path TEXT, image_type INTEGER, size INTEGER);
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
            "INSERT INTO tbconversation VALUES ('g_contract', 0, '契约测试群', 4, 0, ?1, 0, 0, 1000, 0, '', 1)",
            params![t0 + 10_000],
        )
        .unwrap();
        // im_image_info 同时注入账号内合法图、父目录越界图与内部越狱符号链接
        conn.execute(
            "INSERT INTO im_image_info VALUES (101, 'media://ok', ?1, 1, 12)",
            params![ok_img.to_string_lossy().to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO im_image_info VALUES (101, 'media://outside', ?1, 1, 12)",
            params![outside_img.to_string_lossy().to_string()],
        )
        .unwrap();
        if let Some(ref sym) = escape_link {
            conn.execute(
                "INSERT INTO im_image_info VALUES (101, 'media://sym', ?1, 1, 12)",
                params![sym.to_string_lossy().to_string()],
            )
            .unwrap();
        }
        let img_json = json!({
            "text": "带图消息",
            "blurredPath": outside_img.to_string_lossy().to_string(),
        })
        .to_string();
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (101, 'g_contract', 2000, ?1, 2, ?2, 0, '{}', '[]', 0)",
            params![t0 + 1_000, img_json],
        )
        .unwrap();
        // 第 2 条消息测试顶层 blurredPath 指向账号父目录越界文件必须被拒绝
        let blurred_outside_json = json!({
            "text": "第二条",
            "blurredPath": outside_img.to_string_lossy().to_string(),
        })
        .to_string();
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (102, 'g_contract', 2000, ?1, 2, ?2, 0, '{}', '[]', 0)",
            params![t0 + 5_000, blurred_outside_json],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (103, 'g_contract', 2000, ?1, 1, '{\"text\":\"已撤回\"}', 1, '{}', '[]', 0)",
            params![t0 + 8_000],
        )
        .unwrap();
    }
    let mut bytes = fs::read(&plain_path).unwrap();
    let key = crypto::derive_key_v3(&my_uid.to_string(), salt);
    let cipher = aes::Aes128::new(GenericArray::from_slice(&key));
    for page in bytes.as_chunks_mut::<4096>().0 {
        for chunk in page.as_chunks_mut::<16>().0 {
            cipher.encrypt_block(GenericArray::from_mut_slice(chunk));
        }
    }
    fs::write(account_dir.join("DBFiles").join("dingtalk.db"), bytes).unwrap();

    let dt = DingTalkSource::new(
        DEFAULT_DINGTALK_SOURCE_ID,
        dir.path().join("snapshots"),
        DingTalkConfig {
            dir: account_dir.to_string_lossy().to_string(),
            uid: my_uid.to_string(),
        },
        None,
    )
    .unwrap();

    assert_chat_source_contract(
        &dt,
        "g_contract",
        ("101", "102"),
        "103",
        t0,
        &ok_img,
        &outside_img,
        escape_link.as_deref(),
    );
}

#[test]
fn simulator_virtual_clock_drives_quiet_window_and_cooldowns_instantly() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo-oms");
    fs::create_dir_all(&repo).unwrap();

    let t0 = 1_700_000_000_000i64;
    let clock = Arc::new(VirtualClock::new(t0));
    let fake = Arc::new(FakeSource::new(
        "wechat:sim",
        "wechat",
        "微信",
        SelfIdentity {
            id: "wxid_me".into(),
            names: vec!["我自己".into()],
        },
    ));
    fake.add_conversation(ChatConversation {
        source: "wechat:sim".into(),
        conv_id: "wxid_zhangsan".into(),
        kind: ConvKind::Direct,
        title: "张三".into(),
        nick_name: String::new(),
        peer_id: "wxid_zhangsan".into(),
        member_count: 2,
        last_active: t0,
        is_bot: false,
    });

    // Mock LLM：固定返回 create 决策，验证纯离线无需配置 HTTP endpoint 或 API Key
    let provider = Arc::new(MockLlmProvider::from_replies(vec![
        Ok(ChatReply {
            message: json!({
                "role": "assistant",
                "content": json!({
                    "action": "create",
                    "targetTaskId": null,
                    "intent": "bug",
                    "title": "下单接口 500 排查",
                    "projectIds": [],
                    "needFallback": false,
                    "contextSummary": "",
                    "routingMode": "bound",
                    "routingReason": "微信单聊报错"
                }).to_string()
            }),
            finish_reason: Some("stop".into()),
            usage: Some(TokenUsage {
                input_tokens: 100,
                output_tokens: 30,
                total_tokens: 130,
                cached_input_tokens: None,
                reasoning_tokens: None,
            }),
        }),
        Ok(ChatReply {
            message: json!({
                "role": "assistant",
                "content": json!({
                    "action": "create",
                    "targetTaskId": null,
                    "intent": "bug",
                    "title": "新的导出异常",
                    "projectIds": [],
                    "needFallback": false,
                    "contextSummary": "",
                    "routingMode": "bound",
                    "routingReason": "超过冷却窗后新问题"
                }).to_string()
            }),
            finish_reason: Some("stop".into()),
            usage: None,
        }),
        Ok(ChatReply {
            message: json!({
                "role": "assistant",
                "content": json!({
                    "action": "create",
                    "targetTaskId": null,
                    "intent": "bug",
                    "title": "冷却后新提问",
                    "projectIds": [],
                    "needFallback": false,
                    "contextSummary": "",
                    "routingMode": "bound",
                    "routingReason": "超过作废冷却窗"
                }).to_string()
            }),
            finish_reason: Some("stop".into()),
            usage: None,
        }),
    ]));

    let hub = Arc::new(SourceHub::new(vec![fake.clone()]));
    let engine = Arc::new(BuiltinEngine::new(provider.clone()));
    let svc = Service::with_deps(dir.path().join("data").as_path(), "0.3.0", clock.clone(), engine, hub).unwrap();

    let proj = svc
        .save_project(ProjectInput {
            id: None,
            name: "OMS订单服务".into(),
            aliases: vec!["oms".into()],
            path: repo.to_string_lossy().to_string(),
            notes: String::new(),
        })
        .unwrap();
    svc.save_binding(BindingInput {
        id: None,
        source: Some("wechat:sim".into()),
        kind: "direct".into(),
        target_id: "wxid_zhangsan".into(),
        target_name: "张三".into(),
        project_ids: vec![proj.id],
        trigger_mode: None,
        hint: String::new(),
        enabled: true,
    })
    .unwrap();

    // 1) 连发两条消息落在 10s 静默期内 -> poll_source(false) 延迟处理
    fake.push_message(mk_msg(
        "wechat:sim",
        "wxid_zhangsan",
        "m1",
        "wxid_zhangsan",
        "张三",
        t0 + 1_000,
        "在吗",
    ));
    fake.push_message(mk_msg(
        "wechat:sim",
        "wxid_zhangsan",
        "m2",
        "wxid_zhangsan",
        "张三",
        t0 + 4_000,
        "下单接口报 500 了帮忙查下",
    ));
    clock.set_ms(t0 + 6_000);
    assert!(!svc.poll_source(false).unwrap());
    assert!(svc.list_todos().unwrap().is_empty(), "10s 静默期内应延迟分诊");

    // 2) VirtualClock 推进 11 秒 -> 立即合批为 1 个任务（零真实 sleep）
    clock.advance_secs(11);
    assert!(svc.poll_source(false).unwrap());
    let todos = svc.list_todos().unwrap();
    assert_eq!(todos.len(), 1);
    assert_eq!(todos[0].source, "wechat:sim");
    assert_eq!(todos[0].messages.len(), 2);

    // 验证分诊提示词中已注入「微信」而非硬编码「钉钉」
    let recorded = provider.recorded_requests();
    assert_eq!(recorded.len(), 1);
    let sys_prompt = recorded[0].messages[0]["content"].as_str().unwrap_or("");
    assert!(sys_prompt.contains("微信"), "分诊提示词应注入微信平台名：{sys_prompt}");
    assert!(!sys_prompt.contains("钉钉"), "微信源分诊提示词不应硬编码钉钉：{sys_prompt}");

    // 3) 标记完成后 10 分钟内对方发收尾确认「好的我试下」-> 命中 15m done 冷却，静默挂载
    let done = svc.complete_todo(&todos[0].id, Some("已定位".into())).unwrap();
    clock.advance_mins(10);
    fake.push_message(mk_msg(
        "wechat:sim",
        "wxid_zhangsan",
        "m3",
        "wxid_zhangsan",
        "张三",
        clock.now_ms(),
        "好的我试下",
    ));
    assert!(!svc.poll_source(true).unwrap());
    let after_done_ack = svc.list_todos().unwrap();
    assert_eq!(after_done_ack.len(), 1);
    assert_eq!(after_done_ack[0].id, done.id);
    assert_eq!(after_done_ack[0].messages.len(), 3);

    // 4) 新建第二个任务并作废 -> 10 分钟内普通延续被 20m voided 冷却拦截；推进到 21 分钟后解除拦截
    clock.advance_mins(20);
    fake.push_message(mk_msg(
        "wechat:sim",
        "wxid_zhangsan",
        "m4",
        "wxid_zhangsan",
        "张三",
        clock.now_ms(),
        "导出接口也报 500 了，帮忙查下",
    ));
    assert!(svc.poll_source(true).unwrap());
    let second = svc
        .list_todos()
        .unwrap()
        .into_iter()
        .find(|t| t.id != done.id)
        .unwrap();
    svc.void_todo(&second.id).unwrap();

    clock.advance_mins(10);
    fake.push_message(mk_msg(
        "wechat:sim",
        "wxid_zhangsan",
        "m5",
        "wxid_zhangsan",
        "张三",
        clock.now_ms(),
        "那我先不改了，回头再说",
    ));
    assert!(!svc.poll_source(true).unwrap(), "10 分钟内应被 20m voided 冷却拦截");
    assert_eq!(svc.list_todos().unwrap().len(), 2);

    // 推进到超过 20m voided 冷却后，同人再发消息应正常进入分诊并建新任务
    clock.advance_mins(15);
    fake.push_message(mk_msg(
        "wechat:sim",
        "wxid_zhangsan",
        "m6",
        "wxid_zhangsan",
        "张三",
        clock.now_ms(),
        "顺便帮查下退款单为什么没入账",
    ));
    assert!(svc.poll_source(true).unwrap());
    assert_eq!(svc.list_todos().unwrap().len(), 3);
}

#[test]
fn multi_source_coexistence_isolates_ids_bindings_prompts_and_audit() {
    let dir = tempfile::tempdir().unwrap();
    let repo_wx = dir.path().join("repo-wx");
    let repo_dt = dir.path().join("repo-dt");
    fs::create_dir_all(&repo_wx).unwrap();
    fs::create_dir_all(&repo_dt).unwrap();
    fs::write(repo_wx.join("WxOrder.java"), "class WxOrder {}").unwrap();
    fs::write(repo_dt.join("DtOrder.java"), "class DtOrder {}").unwrap();

    let t0 = 1_700_000_000_000i64;
    let clock = Arc::new(VirtualClock::new(t0));

    let dt_src = Arc::new(FakeSource::new(
        DEFAULT_DINGTALK_SOURCE_ID,
        "dingtalk",
        "钉钉",
        SelfIdentity {
            id: "1000".into(),
            names: vec!["钉钉我".into()],
        },
    ));
    let wx_src = Arc::new(FakeSource::new(
        "wechat:default",
        "wechat",
        "微信",
        SelfIdentity {
            id: "wxid_me".into(),
            names: vec!["微信我".into()],
        },
    ));

    // 故意在两个数据源使用完全相同的 conv_id 与 msg_id！
    for src in [&dt_src, &wx_src] {
        src.add_conversation(ChatConversation {
            source: src.id().into(),
            conv_id: "shared_room".into(),
            kind: ConvKind::Group,
            title: format!("{}研发群", src.platform_label()),
            nick_name: String::new(),
            peer_id: String::new(),
            member_count: 10,
            last_active: t0,
            is_bot: false,
        });
    }

    let mut dt_msg = mk_msg(
        DEFAULT_DINGTALK_SOURCE_ID,
        "shared_room",
        "same_mid_001",
        "2000",
        "张三",
        t0 + 1_000,
        "@我 钉钉这边订单超时了",
    );
    dt_msg.mentions.me = true;
    dt_src.push_message(dt_msg);

    let mut wx_msg = mk_msg(
        "wechat:default",
        "shared_room",
        "same_mid_001",
        "wxid_zs",
        "张三",
        t0 + 2_000,
        "@我 微信这边支付回调失败了",
    );
    wx_msg.mentions.me = true;
    wx_src.push_message(wx_msg);

    // 动态 Mock Provider：根据是否带 tools 区分分诊与分析，并记录所有 system prompt
    let seen_sys_prompts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = seen_sys_prompts.clone();
    let provider = Arc::new(MockLlmProvider::from_handler(move |req| {
        if let Some(sys) = req.messages.first().and_then(|m| m["content"].as_str()) {
            seen_clone.lock().unwrap().push(sys.to_string());
        }
        if !req.tools.is_empty() {
            Ok(ChatReply {
                message: json!({
                    "role": "assistant",
                    "content": "## 定位结论\n- 已定位根因。\n## 建议回复\n已核实，稍后修复。"
                }),
                finish_reason: Some("stop".into()),
                usage: None,
            })
        } else {
            Ok(ChatReply {
                message: json!({
                    "role": "assistant",
                    "content": json!({
                        "action": "create",
                        "targetTaskId": null,
                        "intent": "bug",
                        "title": "线上问题排查",
                        "projectIds": [],
                        "needFallback": false,
                        "contextSummary": "",
                        "routingMode": "bound",
                        "routingReason": "按源绑定路由"
                    }).to_string()
                }),
                finish_reason: Some("stop".into()),
                usage: None,
            })
        }
    }));

    let hub = Arc::new(SourceHub::new(vec![dt_src, wx_src]));
    let engine = Arc::new(BuiltinEngine::new(provider));
    let svc = Service::with_deps(
        dir.path().join("data").as_path(),
        "0.3.0",
        clock.clone(),
        engine,
        hub,
    )
    .unwrap();
    svc.save_settings(Settings {
        audit_enabled: true,
        ..Settings::default()
    })
    .unwrap();

    let proj_dt = svc
        .save_project(ProjectInput {
            id: None,
            name: "钉钉侧订单系统".into(),
            aliases: vec![],
            path: repo_dt.to_string_lossy().to_string(),
            notes: String::new(),
        })
        .unwrap();
    let proj_wx = svc
        .save_project(ProjectInput {
            id: None,
            name: "微信侧支付系统".into(),
            aliases: vec![],
            path: repo_wx.to_string_lossy().to_string(),
            notes: String::new(),
        })
        .unwrap();

    svc.save_binding(BindingInput {
        id: None,
        source: Some(DEFAULT_DINGTALK_SOURCE_ID.into()),
        kind: "group".into(),
        target_id: "shared_room".into(),
        target_name: "钉钉研发群".into(),
        project_ids: vec![proj_dt.id.clone()],
        trigger_mode: None,
        hint: String::new(),
        enabled: true,
    })
    .unwrap();
    svc.save_binding(BindingInput {
        id: None,
        source: Some("wechat:default".into()),
        kind: "group".into(),
        target_id: "shared_room".into(),
        target_name: "微信研发群".into(),
        project_ids: vec![proj_wx.id.clone()],
        trigger_mode: None,
        hint: String::new(),
        enabled: true,
    })
    .unwrap();

    clock.advance_secs(30);
    assert!(svc.poll_source(true).unwrap());

    let boot = svc.bootstrap().unwrap();
    assert_eq!(boot.sources.len(), 2, "Bootstrap.sources 应包含全部 2 个数据源状态");
    assert_eq!(boot.conversations.len(), 2, "同名 conv_id 跨源不应覆盖");
    assert_eq!(boot.todos.len(), 2, "同 conv_id + msg_id 跨源应独立建单且互不冲突");

    let todo_dt = boot
        .todos
        .iter()
        .find(|t| t.source == DEFAULT_DINGTALK_SOURCE_ID)
        .unwrap();
    let todo_wx = boot
        .todos
        .iter()
        .find(|t| t.source == "wechat:default")
        .unwrap();
    assert_eq!(todo_dt.project_ids, vec![proj_dt.id]);
    assert_eq!(todo_wx.project_ids, vec![proj_wx.id]);

    // 连续消费两个 pending 任务，验证 Stage 2 系统提示词分别注入「钉钉」与「微信」
    assert!(svc.run_one_detection().unwrap());
    assert!(svc.run_one_detection().unwrap());
    assert!(!svc.run_one_detection().unwrap());

    let prompts = seen_sys_prompts.lock().unwrap();
    assert!(prompts.iter().any(|p| p.contains("微信") && p.contains("只读工具")));
    assert!(prompts.iter().any(|p| p.contains("钉钉") && p.contains("只读工具")));

    // 单任务审计导出应严格按 todo.source 拉取对应渠道的原始消息，不串台
    let wx_audit = svc
        .export_todo_audit_markdown(&AuditTodoExportInput {
            todo_id: todo_wx.id.clone(),
            redact: false,
            redact_projects: false,
        })
        .unwrap();
    assert!(wx_audit.markdown.contains("微信这边支付回调失败了"));
    assert!(!wx_audit.markdown.contains("钉钉这边订单超时了"));

    // 批量审计导出脱敏：同 cid 的两个不同平台群绝不能被 Redactor 合并成同一个「群聊_01」
    let batch_redacted = svc
        .export_audit_markdown(&AuditExportInput {
            cids: vec!["shared_room".into()],
            targets: vec![],
            days: 7,
            redact: true,
            redact_projects: false,
            include_bots: false,
            compact: false,
        })
        .unwrap();
    assert_eq!(batch_redacted.conversation_count, 2);
    assert!(batch_redacted.markdown.contains("群聊_01"));
    assert!(
        batch_redacted.markdown.contains("群聊_02"),
        "跨源同 cid 脱敏应分配不同群代号：{}",
        batch_redacted.markdown
    );

    // 批量审计导出精确 targets：只导出微信侧的 shared_room，不混入钉钉消息
    let wx_only = svc
        .export_audit_markdown(&AuditExportInput {
            cids: vec![],
            targets: vec![AuditExportTarget {
                source: "wechat:default".into(),
                cid: "shared_room".into(),
            }],
            days: 7,
            redact: false,
            redact_projects: false,
            include_bots: false,
            compact: false,
        })
        .unwrap();
    assert_eq!(wx_only.conversation_count, 1);
    assert!(wx_only.markdown.contains("微信这边支付回调失败了"));
    assert!(!wx_only.markdown.contains("钉钉这边订单超时了"));
}

#[test]
fn record_replay_provider_replays_full_detection_flow_and_push_inbox_prunes_by_ttl() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo-pay");
    fs::create_dir_all(&repo).unwrap();
    fs::write(repo.join("PayService.java"), "class PayService { int amount; }").unwrap();

    let t0 = 1_700_000_000_000i64;
    let clock = Arc::new(VirtualClock::new(t0));

    // 1) 录制一次包含工具调用的完整分诊+分析流程
    let inner_mock = Arc::new(MockLlmProvider::from_replies(vec![
        // Stage 1 triage
        Ok(ChatReply {
            message: json!({
                "role": "assistant",
                "content": json!({
                    "action": "create",
                    "targetTaskId": null,
                    "intent": "bug",
                    "title": "PayService 金额字段排查",
                    "projectIds": [],
                    "needFallback": false,
                    "contextSummary": "",
                    "routingMode": "bound",
                    "routingReason": "命中支付项目"
                }).to_string()
            }),
            finish_reason: Some("stop".into()),
            usage: None,
        }),
        // Stage 2 round 1: tool call list_dir
        Ok(ChatReply {
            message: json!({
                "role": "assistant",
                "content": "",
                "tool_calls": [{
                    "id": "call_ls",
                    "type": "function",
                    "function": { "name": "list_dir", "arguments": "{}" }
                }]
            }),
            finish_reason: Some("tool_calls".into()),
            usage: None,
        }),
        // Stage 2 round 2: final answer
        Ok(ChatReply {
            message: json!({
                "role": "assistant",
                "content": "## 定位结论\n- 已检查 PayService.java 金额字段。\n## 建议回复\n已排查 PayService.java，字段类型需改为 BigDecimal。"
            }),
            finish_reason: Some("stop".into()),
            usage: None,
        }),
    ]));
    let recorder = Arc::new(RecordReplayProvider::recorder(inner_mock));

    let data_dir_1 = dir.path().join("run1");
    let hub1 = Arc::new(SourceHub::default());
    let svc1 = Service::with_deps(
        &data_dir_1,
        "0.3.0",
        clock.clone(),
        Arc::new(BuiltinEngine::new(recorder.clone())),
        hub1.clone(),
    )
    .unwrap();
    let push_src = Arc::new(PushInboxSource::new(
        svc1.db_path().to_path_buf(),
        PushInboxConfig {
            id: "wechat:bridge".into(),
            platform: "wechat".into(),
            platform_label: "微信".into(),
            self_identity: SelfIdentity {
                id: "wxid_me".into(),
                names: vec!["我".into()],
            },
            allowed_image_roots: Vec::new(),
        },
        clock.clone(),
    ));
    hub1.register(push_src.clone());

    let p1 = svc1
        .save_project(ProjectInput {
            id: None,
            name: "支付服务".into(),
            aliases: vec!["pay".into()],
            path: repo.to_string_lossy().to_string(),
            notes: String::new(),
        })
        .unwrap();
    svc1.save_binding(BindingInput {
        id: None,
        source: Some("wechat:bridge".into()),
        kind: "direct".into(),
        target_id: "wxid_bob".into(),
        target_name: "老李".into(),
        project_ids: vec![p1.id],
        trigger_mode: None,
        hint: String::new(),
        enabled: true,
    })
    .unwrap();

    push_src
        .push_message(
            mk_msg(
                "wechat:bridge",
                "wxid_bob",
                "wx_pay_1",
                "wxid_bob",
                "老李",
                t0 + 1_000,
                "PayService 金额字段是不是 int 溢出了？",
            ),
            ConvKind::Direct,
            "老李",
            "wxid_bob",
        )
        .unwrap();

    clock.advance_secs(20);
    assert!(svc1.poll_source(true).unwrap());
    assert!(svc1.run_one_detection().unwrap());
    let todo1 = svc1.list_todos().unwrap().pop().unwrap();
    assert_eq!(todo1.status, "reviewing");
    assert_eq!(todo1.tool_trace.len(), 1);
    assert!(todo1.reply_draft.as_deref().unwrap_or("").contains("BigDecimal"));

    // 推进 3 小时并触发一次轮询 -> inbox_messages 超过默认 2h TTL 被自动清理，而 todos 保留完好
    clock.advance_mins(180);
    let _ = svc1.poll_source(true).unwrap();
    assert!(
        push_src.open().unwrap().fetch_since(0, 100).unwrap().is_empty(),
        "未开启审计时超过 2 小时的推送源 inbox_messages 应被自动清理"
    );
    assert_eq!(svc1.list_todos().unwrap().len(), 1);

    // 2) 导出录制磁带 JSON，在全新 Service 中完全离线零成本回放，验证结果一致
    let cassette_json = recorder.export_json().unwrap();
    let entries: Vec<Value> = serde_json::from_str(&cassette_json).unwrap();
    assert_eq!(entries.len(), 3, "应录制 1 次分诊 + 2 轮分析请求");

    let replay_provider = Arc::new(RecordReplayProvider::from_json(&cassette_json).unwrap());
    let clock2 = Arc::new(VirtualClock::new(t0));
    let fake2 = Arc::new(FakeSource::new(
        "wechat:bridge",
        "wechat",
        "微信",
        SelfIdentity {
            id: "wxid_me".into(),
            names: vec!["我".into()],
        },
    ));
    fake2.add_conversation(ChatConversation {
        source: "wechat:bridge".into(),
        conv_id: "wxid_bob".into(),
        kind: ConvKind::Direct,
        title: "老李".into(),
        nick_name: String::new(),
        peer_id: "wxid_bob".into(),
        member_count: 2,
        last_active: t0,
        is_bot: false,
    });
    fake2.push_message(mk_msg(
        "wechat:bridge",
        "wxid_bob",
        "wx_pay_1",
        "wxid_bob",
        "老李",
        t0 + 1_000,
        "PayService 金额字段是不是 int 溢出了？",
    ));
    let svc2 = Service::with_deps(
        dir.path().join("run2").as_path(),
        "0.3.0",
        clock2.clone(),
        Arc::new(BuiltinEngine::new(replay_provider)),
        Arc::new(SourceHub::new(vec![fake2])),
    )
    .unwrap();
    let p2 = svc2
        .save_project(ProjectInput {
            id: None,
            name: "支付服务".into(),
            aliases: vec!["pay".into()],
            path: repo.to_string_lossy().to_string(),
            notes: String::new(),
        })
        .unwrap();
    svc2.save_binding(BindingInput {
        id: None,
        source: Some("wechat:bridge".into()),
        kind: "direct".into(),
        target_id: "wxid_bob".into(),
        target_name: "老李".into(),
        project_ids: vec![p2.id],
        trigger_mode: None,
        hint: String::new(),
        enabled: true,
    })
    .unwrap();
    clock2.advance_secs(20);
    assert!(svc2.poll_source(true).unwrap());
    assert!(svc2.run_one_detection().unwrap());
    let todo2 = svc2.list_todos().unwrap().pop().unwrap();
    assert_eq!(todo2.report_md, todo1.report_md);
    assert_eq!(todo2.reply_draft, todo1.reply_draft);
    assert_eq!(todo2.tool_trace.len(), todo1.tool_trace.len());
}

#[test]
fn simulator_human_takeover_and_supervisor_four_actions_on_wechat_source() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo-crm");
    fs::create_dir_all(&repo).unwrap();

    let t0 = 1_700_000_000_000i64;
    let clock = Arc::new(VirtualClock::new(t0));
    let wx = Arc::new(FakeSource::new(
        "wechat:work",
        "wechat",
        "微信",
        SelfIdentity {
            id: "wxid_me".into(),
            names: vec!["我".into()],
        },
    ));
    for (cid, name) in [("wx_u1", "王五"), ("wx_u2", "赵六")] {
        wx.add_conversation(ChatConversation {
            source: "wechat:work".into(),
            conv_id: cid.into(),
            kind: ConvKind::Direct,
            title: name.into(),
            nick_name: String::new(),
            peer_id: cid.into(),
            member_count: 2,
            last_active: t0,
            is_bot: false,
        });
    }

    let provider = Arc::new(MockLlmProvider::from_handler(|req| {
        let sys = req
            .messages
            .first()
            .and_then(|m| m["content"].as_str())
            .unwrap_or("");
        let user = req
            .messages
            .get(1)
            .and_then(|m| m["content"].as_str())
            .unwrap_or("");
        if sys.contains("轻量裁判") {
            assert!(sys.contains("微信"), "轻量裁判提示词应注入微信平台名");
            let latest = user.split("【刚刚收到的新消息】").nth(1).unwrap_or(user);
            let decision = if latest.contains("不急你先忙") {
                json!({ "action": "append_silent", "reason": "仅礼貌旁白" })
            } else if latest.contains("补充日志行号") {
                json!({ "action": "append_steer", "reason": "提供关键定位线索" })
            } else if latest.contains("顺便换个问题") {
                json!({ "action": "new_task", "reason": "切换全新独立问题" })
            } else if latest.contains("已经好了不用查了") {
                json!({ "action": "stop_resolved", "reason": "对方已确认恢复" })
            } else {
                json!({ "action": "append_silent", "reason": "默认" })
            };
            Ok(MockLlmProvider::text_reply(decision.to_string()))
        } else {
            Ok(MockLlmProvider::text_reply(
                json!({
                    "action": "create",
                    "targetTaskId": null,
                    "intent": "bug",
                    "title": "CRM 异常排查",
                    "projectIds": [],
                    "needFallback": false,
                    "contextSummary": "",
                    "routingMode": "bound",
                    "routingReason": "新建微信单聊任务"
                })
                .to_string(),
            ))
        }
    }));

    let svc = Service::with_deps(
        dir.path().join("data").as_path(),
        "0.3.0",
        clock.clone(),
        Arc::new(BuiltinEngine::new(provider)),
        Arc::new(SourceHub::new(vec![wx.clone()])),
    )
    .unwrap();
    let proj = svc
        .save_project(ProjectInput {
            id: None,
            name: "CRM系统".into(),
            aliases: vec!["crm".into()],
            path: repo.to_string_lossy().to_string(),
            notes: String::new(),
        })
        .unwrap();
    for (uid, name) in [("wx_u1", "王五"), ("wx_u2", "赵六")] {
        svc.save_binding(BindingInput {
            id: None,
            source: Some("wechat:work".into()),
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

    // 1) 会话 wx_u1：建单后我方秒回「改好了你再试试」-> 0ms 人工接管刹车，文案带「微信」
    wx.push_message(mk_msg(
        "wechat:work",
        "wx_u1",
        "u1_1",
        "wx_u1",
        "王五",
        t0 + 1_000,
        "客户详情页打不开，帮看下",
    ));
    clock.advance_secs(20);
    assert!(svc.poll_source(true).unwrap());

    let mut mine_fix = mk_msg(
        "wechat:work",
        "wx_u1",
        "u1_2",
        "wxid_me",
        "我",
        clock.now_ms(),
        "改好了你再试试",
    );
    mine_fix.is_mine = true;
    wx.push_message(mine_fix);
    assert!(svc.poll_source(true).unwrap());
    let u1_todo = svc
        .list_todos()
        .unwrap()
        .into_iter()
        .find(|t| t.cid == "wx_u1")
        .unwrap();
    assert_eq!(u1_todo.status, "stopped");
    assert!(
        u1_todo.routing_reason.contains("微信"),
        "人工接管文案应动态包含平台名：{}",
        u1_todo.routing_reason
    );

    // 2) 会话 wx_u2：依次验证 Supervisor 4 路分流（append_silent / append_steer / new_task / stop_resolved）
    wx.push_message(mk_msg(
        "wechat:work",
        "wx_u2",
        "u2_1",
        "wx_u2",
        "赵六",
        clock.now_ms() + 1_000,
        "合同审批提交报 500，帮查下",
    ));
    clock.advance_secs(20);
    assert!(svc.poll_source(true).unwrap());
    let u2_initial = svc
        .list_todos()
        .unwrap()
        .into_iter()
        .find(|t| t.cid == "wx_u2")
        .unwrap();

    // 2a) append_silent
    wx.push_message(mk_msg(
        "wechat:work",
        "wx_u2",
        "u2_2",
        "wx_u2",
        "赵六",
        clock.now_ms() + 1_000,
        "不急你先忙，忙完再看就行",
    ));
    clock.advance_secs(20);
    assert!(!svc.poll_source(true).unwrap());

    // 2b) append_steer (pending 态重入队并挂载消息)
    wx.push_message(mk_msg(
        "wechat:work",
        "wx_u2",
        "u2_3",
        "wx_u2",
        "赵六",
        clock.now_ms() + 1_000,
        "补充日志行号：ContractService.java:99",
    ));
    clock.advance_secs(20);
    assert!(svc.poll_source(true).unwrap());

    // 2c) new_task -> 路由到分诊并新建第 2 个 wx_u2 任务
    wx.push_message(mk_msg(
        "wechat:work",
        "wx_u2",
        "u2_4",
        "wx_u2",
        "赵六",
        clock.now_ms() + 1_000,
        "顺便换个问题，发票导出字段为什么为空",
    ));
    clock.advance_secs(20);
    assert!(svc.poll_source(true).unwrap());
    let u2_todos: Vec<_> = svc
        .list_todos()
        .unwrap()
        .into_iter()
        .filter(|t| t.cid == "wx_u2")
        .collect();
    assert_eq!(u2_todos.len(), 2, "Supervisor 返回 new_task 应新建独立任务");
    let first_u2 = u2_todos.iter().find(|t| t.id == u2_initial.id).unwrap();
    assert_eq!(first_u2.messages.len(), 3, "原任务应含首条+旁白+线索共 3 条消息");

    // 2d) stop_resolved -> 自动停掉最新的活跃任务
    wx.push_message(mk_msg(
        "wechat:work",
        "wx_u2",
        "u2_5",
        "wx_u2",
        "赵六",
        clock.now_ms() + 1_000,
        "发票那个已经好了不用查了，刚才缓存刷新了",
    ));
    clock.advance_secs(20);
    assert!(svc.poll_source(true).unwrap());
    let latest_u2 = svc
        .list_todos()
        .unwrap()
        .into_iter()
        .find(|t| t.cid == "wx_u2" && t.id != u2_initial.id)
        .unwrap();
    assert_eq!(latest_u2.status, "stopped");
    assert!(latest_u2.routing_reason.contains("对方已确认恢复"));
}

#[test]
fn settings_bidirectional_sync_and_inbox_prune_on_pause_or_audit_toggle() {
    let dir = tempfile::tempdir().unwrap();
    let t0 = 1_700_000_000_000i64;
    let clock = Arc::new(VirtualClock::new(t0));
    let hub = Arc::new(SourceHub::default());
    let engine = Arc::new(BuiltinEngine::new(Arc::new(MockLlmProvider::from_replies(vec![]))));
    let svc = Service::with_deps(dir.path().join("data").as_path(), "0.3.0", clock.clone(), engine, hub.clone()).unwrap();

    // 1) 保存含非钉钉源与扩展选项的配置
    let initial = Settings {
        dingtalk_dir: "/dt/acc1".into(),
        uid: "1000".into(),
        audit_enabled: true,
        sources: vec![
            SourceConfig {
                id: DEFAULT_DINGTALK_SOURCE_ID.into(),
                platform: "dingtalk".into(),
                enabled: true,
                poll_interval_secs: 5,
                options: json!({ "dir": "/dt/acc1", "uid": "1000", "customFlag": true }),
            },
            SourceConfig {
                id: "wechat:work".into(),
                platform: "wechat".into(),
                enabled: true,
                poll_interval_secs: 5,
                options: json!({ "bridgeUrl": "http://127.0.0.1:9999" }),
            },
        ],
        ..Settings::default()
    };
    let saved1 = svc.save_settings(initial).unwrap();
    assert_eq!(saved1.sources.len(), 2);
    assert_eq!(saved1.sources[0].options["customFlag"], json!(true));

    // 2) 模拟旧前端清空 dingtalkDir 回自动发现（同时回传旧 sources）
    let mut cleared = saved1.clone();
    cleared.dingtalk_dir = String::new();
    let saved2 = svc.save_settings(cleared).unwrap();
    assert_eq!(saved2.dingtalk_dir, "");
    assert_eq!(saved2.sources[0].option_str("dir"), "");
    assert_eq!(saved2.sources[0].options["customFlag"], json!(true));
    assert_eq!(saved2.sources.len(), 2);

    // 3) 直接通过 sources[dingtalk:main].options 修改目录 -> 反向回填顶层 dingtalk_dir
    let mut via_sources = saved2.clone();
    via_sources.sources[0].options["dir"] = json!("/dt/acc2");
    let saved3 = svc.save_settings(via_sources).unwrap();
    assert_eq!(saved3.dingtalk_dir, "/dt/acc2");
    assert_eq!(saved3.sources[0].option_str("dir"), "/dt/acc2");

    // 4) 旧 JSON 省略 sources 字段保存 -> 不得擦除非钉钉源 wechat:work
    let legacy_json = json!({
        "theme": "dark",
        "accent": "jade",
        "dingtalkDir": "/dt/acc2",
        "uid": "1000",
        "pollIntervalSecs": 10,
        "auditEnabled": true
    });
    let legacy_settings: Settings = serde_json::from_value(legacy_json).unwrap();
    let saved4 = svc.save_settings(legacy_settings).unwrap();
    assert_eq!(saved4.accent, "blue", "旧默认 accent=jade 应自动收敛到 blue");
    assert_eq!(saved4.sources.len(), 2, "省略 sources 不得抹除已有 wechat:work 配置");
    assert!(saved4.sources.iter().any(|s| s.id == "wechat:work"));

    // 5) 推送源写入消息后：暂停监听期间仍按 TTL 清理；关闭 audit_enabled 时立即收缩到 2h TTL
    let push = Arc::new(PushInboxSource::new(
        svc.db_path().to_path_buf(),
        PushInboxConfig {
            id: "wechat:work".into(),
            platform: "wechat".into(),
            platform_label: "微信".into(),
            self_identity: SelfIdentity {
                id: "wxid_me".into(),
                names: vec!["我".into()],
            },
            allowed_image_roots: Vec::new(),
        },
        clock.clone(),
    ));
    hub.register(push.clone());
    push.push_message(
        mk_msg("wechat:work", "c1", "m1", "u1", "张三", t0, "超过 2 小时的消息"),
        ConvKind::Direct,
        "张三",
        "u1",
    )
    .unwrap();

    // 推进 3 小时，保持 audit_enabled=true 且无项目（监听暂停态）-> 30 天内暂保留
    clock.advance_mins(180);
    let _ = svc.poll_source(true).unwrap();
    assert_eq!(push.open().unwrap().fetch_since(0, 100).unwrap().len(), 1);

    // 关闭 audit_enabled -> 立即收缩掉超 2 小时的消息
    let mut disable_audit = saved4.clone();
    disable_audit.audit_enabled = false;
    svc.save_settings(disable_audit).unwrap();
    assert!(
        push.open().unwrap().fetch_since(0, 100).unwrap().is_empty(),
        "关闭审计后应立即清理超过 2 小时的 inbox_messages"
    );

    // 再次写入并在暂停监听态推进 3 小时 -> poll_source 虽然处于暂停态，仍必须按 2h TTL 定时清理
    push.push_message(
        mk_msg("wechat:work", "c1", "m2", "u1", "张三", clock.now_ms(), "暂停期间写入"),
        ConvKind::Direct,
        "张三",
        "u1",
    )
    .unwrap();
    clock.advance_mins(180);
    let _ = svc.poll_source(true).unwrap();
    assert!(
        push.open().unwrap().fetch_since(0, 100).unwrap().is_empty(),
        "暂停监听期间也不应跳过 inbox_messages 的 2h TTL 清理"
    );
}

#[test]
fn review_regressions_conv_kind_serde_push_upsert_readonly_version_and_error_propagation() {
    use dingtalk_mate_core::{
        CoreError, SourceCaps, SourceConvActivity, SourceMeta, SourceSession, SourceStats,
        pipeline::MAX_MESSAGES_PER_SCAN,
    };
    use std::collections::{HashMap, HashSet};

    // #6：统一单轮扫描上限为 1000
    assert_eq!(MAX_MESSAGES_PER_SCAN, 1000);

    // #7：ConvKind::Direct 序列化为 "single"，且同时兼容反序列化 "single" 与 "direct"
    assert_eq!(serde_json::to_string(&ConvKind::Direct).unwrap(), "\"single\"");
    assert_eq!(serde_json::to_string(&ConvKind::Group).unwrap(), "\"group\"");
    assert_eq!(
        serde_json::from_str::<ConvKind>("\"single\"").unwrap(),
        ConvKind::Direct
    );
    assert_eq!(
        serde_json::from_str::<ConvKind>("\"direct\"").unwrap(),
        ConvKind::Direct
    );

    // #3：PushInboxSource 读路径遇到非 v2 旧库时必须明确报错且不改名破坏原文件
    let dir = tempfile::tempdir().unwrap();
    let legacy_db = dir.path().join("legacy.db");
    {
        let conn = rusqlite::Connection::open(&legacy_db).unwrap();
        conn.execute_batch("CREATE TABLE todos (id TEXT PRIMARY KEY);")
            .unwrap();
    }
    let t0 = 1_700_000_000_000i64;
    let clock = Arc::new(VirtualClock::new(t0));
    let push_legacy = PushInboxSource::new(
        legacy_db.clone(),
        PushInboxConfig {
            id: "wechat:legacy".into(),
            platform: "wechat".into(),
            platform_label: "微信".into(),
            self_identity: SelfIdentity {
                id: "wx_me".into(),
                names: vec![],
            },
            allowed_image_roots: vec![],
        },
        clock.clone(),
    );
    let ro_err = push_legacy
        .inspect_fingerprint()
        .expect_err("非 v2 旧库应被只读路径拒绝");
    assert!(
        ro_err.to_string().contains("schema 版本不匹配"),
        "错误信息应明确提示版本不匹配：{ro_err}"
    );
    assert!(legacy_db.exists(), "只读路径绝不能重命名或破坏旧库");
    assert!(!dir.path().join("legacy.db.v1.bak").exists());

    // #4：PushInboxSource 冲突更新必须覆盖发送人/机器人/本人/系统等门禁字段，且保留 recalled 状态
    let v2_db = dir.path().join("v2.db");
    let _store = AppStore::open_with_clock(&v2_db, clock.clone()).unwrap();
    let push = PushInboxSource::new(
        v2_db,
        PushInboxConfig {
            id: "wechat:upsert".into(),
            platform: "wechat".into(),
            platform_label: "微信".into(),
            self_identity: SelfIdentity {
                id: "wx_me".into(),
                names: vec![],
            },
            allowed_image_roots: vec![],
        },
        clock.clone(),
    );
    let mut placeholder = mk_msg("wechat:upsert", "room1", "m_up", "unknown", "", t0, "占位");
    placeholder.is_mine = true;
    placeholder.sender_is_bot = false;
    push.push_message(placeholder, ConvKind::Group, "群1", "")
        .unwrap();

    let mut corrected = mk_msg(
        "wechat:upsert",
        "room1",
        "m_up",
        "wxid_bot",
        "告警机器人",
        t0 + 500,
        "完整正文",
    );
    corrected.is_mine = false;
    corrected.sender_is_bot = true;
    push.push_message(corrected, ConvKind::Group, "群1", "")
        .unwrap();

    let rows = push.open().unwrap().fetch_since(0, 100).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].sender_id, "wxid_bot");
    assert_eq!(rows[0].sender_name, "告警机器人");
    assert!(!rows[0].is_mine);
    assert!(rows[0].sender_is_bot);
    assert_eq!(rows[0].text, "完整正文");

    // 标记撤回后再重推同一消息，不应把 recalled 冲掉
    assert!(push.mark_recalled("room1", "m_up").unwrap());
    push.push_message(
        mk_msg("wechat:upsert", "room1", "m_up", "wxid_bot", "告警机器人", t0 + 500, "重复推送"),
        ConvKind::Group,
        "群1",
        "",
    )
    .unwrap();
    assert!(push.open().unwrap().fetch_since(0, 100).unwrap().is_empty());

    // #2：SourceSession::conversation() 读错误必须向上冒泡，绝不静默结算消息或推进游标
    struct FailingConvSession {
        msg: ChatMessage,
    }
    impl SourceSession for FailingConvSession {
        fn me(&self) -> SelfIdentity {
            SelfIdentity {
                id: "me".into(),
                names: vec![],
            }
        }
        fn conversations(&self) -> dingtalk_mate_core::Result<Vec<ChatConversation>> {
            Ok(vec![])
        }
        fn conversation(&self, _conv_id: &str) -> dingtalk_mate_core::Result<Option<ChatConversation>> {
            Err(CoreError::msg("simulated sqlite busy"))
        }
        fn fetch_since(&self, _cursor_ms: i64, _limit: usize) -> dingtalk_mate_core::Result<Vec<ChatMessage>> {
            Ok(vec![self.msg.clone()])
        }
        fn history(
            &self,
            _conv_id: &str,
            _since_ms: i64,
            _until_ms: i64,
            _limit: usize,
        ) -> dingtalk_mate_core::Result<Vec<ChatMessage>> {
            Ok(vec![])
        }
        fn recent_before(
            &self,
            _conv_id: &str,
            _before_or_at_ms: i64,
            _window_ms: i64,
            _limit: usize,
        ) -> dingtalk_mate_core::Result<Vec<ChatMessage>> {
            Ok(vec![])
        }
        fn active_conversations_since(
            &self,
            _since_ms: i64,
            _include_bots: bool,
        ) -> dingtalk_mate_core::Result<Vec<SourceConvActivity>> {
            Ok(vec![])
        }
        fn messages_for_convs_in_range(
            &self,
            _conv_ids: &[String],
            _since_ms: i64,
            _until_ms: i64,
        ) -> dingtalk_mate_core::Result<HashMap<String, Vec<ChatMessage>>> {
            Ok(HashMap::new())
        }
        fn recalled(&self, _refs: &[MsgRef]) -> dingtalk_mate_core::Result<HashSet<MsgRef>> {
            Ok(HashSet::new())
        }
        fn stats(&self) -> dingtalk_mate_core::Result<SourceStats> {
            Ok(SourceStats::default())
        }
    }
    struct FailingSource {
        msg: ChatMessage,
    }
    impl ChatSource for FailingSource {
        fn id(&self) -> &str {
            "wechat:flaky"
        }
        fn platform(&self) -> &str {
            "wechat"
        }
        fn platform_label(&self) -> &str {
            "微信"
        }
        fn capabilities(&self) -> SourceCaps {
            SourceCaps::default()
        }
        fn inspect_fingerprint(&self) -> dingtalk_mate_core::Result<(SourceMeta, Option<String>)> {
            Ok((
                SourceMeta {
                    configured: true,
                    ..Default::default()
                },
                Some("fp1".into()),
            ))
        }
        fn open(&self) -> dingtalk_mate_core::Result<Box<dyn SourceSession + '_>> {
            Ok(Box::new(FailingConvSession {
                msg: self.msg.clone(),
            }))
        }
    }

    let flaky_msg = mk_msg("wechat:flaky", "c_err", "m_err", "u1", "张三", t0 + 5_000, "重要报错");
    let flaky_src = Arc::new(FailingSource { msg: flaky_msg });
    let hub = Arc::new(SourceHub::new(vec![flaky_src]));
    let engine = Arc::new(BuiltinEngine::new(Arc::new(MockLlmProvider::from_replies(vec![]))));
    let svc = Service::with_deps(
        dir.path().join("flaky_data").as_path(),
        "0.3.0",
        clock.clone(),
        engine,
        hub,
    )
    .unwrap();
    // H7：禁止登记与 data_dir 重叠、根目录或混合斜杠 UNC 的项目路径
    assert!(
        svc.save_project(ProjectInput {
            id: None,
            name: "越界项目".into(),
            aliases: vec![],
            path: dir.path().to_string_lossy().to_string(),
            notes: String::new(),
        })
        .is_err(),
        "覆盖 data_dir 的父目录必须被 save_project 拒绝"
    );
    assert!(
        svc.save_project(ProjectInput {
            id: None,
            name: "UNC项目".into(),
            aliases: vec![],
            path: r"\/evil.corp\share\repo".into(),
            notes: String::new(),
        })
        .is_err(),
        "混合斜杠 UNC 路径必须被 save_project 拒绝"
    );
    let flaky_repo = dir.path().join("flaky_repo");
    fs::create_dir_all(&flaky_repo).unwrap();
    svc.save_project(ProjectInput {
        id: None,
        name: "测试项目".into(),
        aliases: vec![],
        path: flaky_repo.to_string_lossy().to_string(),
        notes: String::new(),
    })
    .unwrap();
    clock.advance_secs(20);
    let err = svc
        .poll_source(true)
        .expect_err("conversation 读失败应让本轮 poll 报错，而不是静默吞错推进游标");
    assert!(err.to_string().contains("simulated sqlite busy"));
    let st = svc.source_status();
    assert!(!st.ok, "失败数据源状态不应标记为 ok=true");
    // 游标不得推进到消息时间戳 t0 + 5_000（应停留在初始 1h 回看起点，远小于 t0 + 5_000）
    assert!(
        st.cursor_ms.unwrap_or(0) < t0,
        "读错误时游标绝不应推进到未处理消息时间：{:?}",
        st.cursor_ms
    );
}

#[test]
fn timeline_image_read_and_silent_hd_upgrade_do_not_retrigger_ai() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let cache_dir = dir.path().join("dingtalk_cache");
    let other_dir = dir.path().join("other_dir");
    fs::create_dir_all(&repo_dir).unwrap();
    fs::create_dir_all(&cache_dir).unwrap();
    fs::create_dir_all(&other_dir).unwrap();

    let blurry_path = cache_dir.join("m1_blurred.png");
    let hd_path = cache_dir.join("m1_hd.png");
    let unrelated_path = cache_dir.join("unrelated.png");
    let outside_path = other_dir.join("outside.png");

    let mut blurry_bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    blurry_bytes.extend_from_slice(&[1u8; 32]);
    let mut hd_bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    hd_bytes.extend_from_slice(&[2u8; 4096]);
    fs::write(&blurry_path, &blurry_bytes).unwrap();
    fs::write(&hd_path, &hd_bytes).unwrap();
    fs::write(&unrelated_path, &blurry_bytes).unwrap();
    fs::write(&outside_path, &blurry_bytes).unwrap();

    let t0 = 1_700_200_000_000i64;
    let clock = Arc::new(VirtualClock::new(t0));
    let fake = Arc::new(
        FakeSource::new(
            "sim:img",
            "dingtalk",
            "钉钉",
            SelfIdentity {
                id: "1000".into(),
                names: vec!["我".into()],
            },
        )
        .with_allowed_image_roots(vec![cache_dir.clone()]),
    );
    fake.add_conversation(ChatConversation {
        source: "sim:img".into(),
        conv_id: "1000:2000".into(),
        kind: ConvKind::Direct,
        title: "张三".into(),
        nick_name: String::new(),
        peer_id: "2000".into(),
        member_count: 2,
        last_active: t0,
        is_bot: false,
    });

    // 1) 初始发送一条带模糊预览图的消息
    let mut msg = mk_msg(
        "sim:img",
        "1000:2000",
        "m_img_1",
        "2000",
        "张三",
        t0 + 1_000,
        "帮我看下这个报错截图 [图片]",
    );
    msg.images = vec![blurry_path.to_string_lossy().to_string()];
    fake.push_message(msg.clone());

    let llm = Arc::new(MockLlmProvider::from_replies(vec![
        // 分诊：建任务
        Ok(MockLlmProvider::text_reply(
            serde_json::json!({
                "action": "create",
                "intent": "bug",
                "title": "排查截图里的报错",
                "projectIds": [],
                "routingMode": "bound",
                "routingReason": "私聊排查"
            })
            .to_string(),
        )),
        // 检测：产出结论
        Ok(MockLlmProvider::text_reply(
            "## 定位结论\n- 已定位问题。\n\n## 建议回复\n已确认原因，我来修复。",
        )),
    ]));
    let engine = Arc::new(BuiltinEngine::new(llm.clone()));
    let hub = Arc::new(SourceHub::new(vec![fake.clone()]));
    let svc = Service::with_deps(
        dir.path().join("data").as_path(),
        "0.3.0",
        clock.clone(),
        engine,
        hub,
    )
    .unwrap();
    let proj = svc
        .save_project(ProjectInput {
            id: None,
            name: "OMS".into(),
            aliases: vec!["oms".into()],
            path: repo_dir.to_string_lossy().to_string(),
            notes: String::new(),
        })
        .unwrap();
    svc.save_binding(BindingInput {
        id: None,
        source: Some("sim:img".into()),
        kind: "direct".into(),
        target_id: "2000".into(),
        target_name: "张三".into(),
        project_ids: vec![proj.id],
        trigger_mode: None,
        hint: String::new(),
        enabled: true,
    })
    .unwrap();

    clock.advance_secs(20);
    assert!(svc.poll_source(true).unwrap());
    assert!(svc.run_one_detection().unwrap());
    let calls_before_upgrade = llm.recorded_requests().len();

    let todos = svc.list_todos().unwrap();
    assert_eq!(todos.len(), 1);
    let todo = &todos[0];
    assert_eq!(todo.status, "reviewing");
    let blurry_canon = fs::canonicalize(&blurry_path)
        .unwrap()
        .to_string_lossy()
        .to_string();
    assert_eq!(todo.messages[0].images, vec![blurry_canon.clone()]);

    // 2) read_todo_image：归属当前任务且在白名单内可正常读取；未归属/越界路径均拒绝
    let img_data = svc.read_todo_image(&todo.id, &blurry_canon).unwrap();
    assert_eq!(img_data.mime, "image/png");
    assert_eq!(img_data.bytes, blurry_bytes.len() as u64);
    assert!(img_data.data_url.starts_with("data:image/png;base64,"));
    assert!(
        svc.read_todo_image(&todo.id, unrelated_path.to_str().unwrap())
            .is_err(),
        "不属于当前任务的同目录图片不得被读取"
    );
    assert!(
        svc.read_todo_image(&todo.id, outside_path.to_str().unwrap())
            .is_err(),
        "越界目录图片不得被读取"
    );

    // 3) 游标推进后（新来一条无害消息把 cursor 推进到 m_img_1 之后），再把 m_img_1 升级为高清图
    let mut newer_mine = mk_msg(
        "sim:img",
        "1000:2000",
        "m_mine_after",
        "1000",
        "我",
        t0 + 60_000,
        "收到我看看",
    );
    newer_mine.is_mine = true;
    fake.push_message(newer_mine);
    clock.advance_secs(70);
    let _ = svc.poll_source(true).unwrap();

    // 模拟钉钉本地缓存落盘高清版本，更新同一条消息的图片路径
    // 10s 内非强制轮询受 60s 独立节流保护，不重复扫描历史图片
    let mut upgraded_msg = msg.clone();
    upgraded_msg.images = vec![hd_path.to_string_lossy().to_string()];
    fake.push_message(upgraded_msg);
    clock.advance_secs(10);
    assert!(
        !svc.poll_source(false).unwrap(),
        "60 秒节流窗口内的非强制轮询应跳过历史图片静默升级扫描"
    );

    // 超过 60 秒节流窗口后，下一次常规非强制轮询即可自动静默升级为高清图
    let mut later_mine = mk_msg(
        "sim:img",
        "1000:2000",
        "m_mine_later",
        "1000",
        "我",
        t0 + 135_000,
        "嗯看到了",
    );
    later_mine.is_mine = true;
    fake.push_message(later_mine);
    clock.advance_secs(60);
    assert!(
        svc.poll_source(false).unwrap(),
        "节流窗口过后，模糊图升级高清应触发 changed 通知刷新前端"
    );

    let after = svc.list_todos().unwrap();
    let hd_canon = fs::canonicalize(&hd_path)
        .unwrap()
        .to_string_lossy()
        .to_string();
    assert_eq!(after[0].messages[0].images, vec![hd_canon.clone()]);
    assert_eq!(after[0].images, vec![hd_canon.clone()]);
    assert_eq!(
        after[0].status, "reviewing",
        "模糊图升级高清必须静默刷新，不得将任务重置为 pending"
    );
    assert!(
        !svc.run_one_detection().unwrap(),
        "静默升级高清后不应有待重跑任务"
    );
    assert_eq!(
        llm.recorded_requests().len(),
        calls_before_upgrade,
        "静默升级高清不得额外消耗任何模型请求 / Token"
    );

    // 升级后可读取到新的高清图内容
    let hd_data = svc.read_todo_image(&after[0].id, &hd_canon).unwrap();
    assert_eq!(hd_data.bytes, hd_bytes.len() as u64);

    // 4) 即使后续出现更小的模糊图也不会反向降级
    fake.push_message(msg);
    clock.advance_secs(10);
    assert!(!svc.poll_source(true).unwrap());
    let final_todos = svc.list_todos().unwrap();
    assert_eq!(final_todos[0].messages[0].images, vec![hd_canon]);
}

#[test]
fn security_and_pipeline_regressions_h4_h16_h17_h18_h19_h20() {
    let dir = tempfile::tempdir().unwrap();
    let repo_a = dir.path().join("repo-a");
    let repo_b = dir.path().join("repo-b");
    fs::create_dir_all(&repo_a).unwrap();
    fs::create_dir_all(&repo_b).unwrap();
    fs::write(repo_a.join("secret.txt"), "repo-a-secret").unwrap();
    fs::write(repo_b.join("api.txt"), "repo-b-api").unwrap();

    let t0 = 1_700_000_000_000i64;
    let clock = Arc::new(VirtualClock::new(t0));
    let fake = Arc::new(FakeSource::new(
        "sim:sec",
        "wechat",
        "微信",
        SelfIdentity {
            id: "me".into(),
            names: vec!["我".into()],
        },
    ));
    fake.add_conversation(ChatConversation {
        source: "sim:sec".into(),
        conv_id: "g_sec".into(),
        kind: ConvKind::Group,
        title: "研发群".into(),
        nick_name: String::new(),
        peer_id: String::new(),
        member_count: 10,
        last_active: t0,
        is_bot: false,
    });
    fake.add_conversation(ChatConversation {
        source: "sim:sec".into(),
        conv_id: "d_sec".into(),
        kind: ConvKind::Direct,
        title: "李四".into(),
        nick_name: String::new(),
        peer_id: "u_lisi".into(),
        member_count: 2,
        last_active: t0,
        is_bot: false,
    });

    let llm = Arc::new(MockLlmProvider::from_replies(vec![]));
    let push_reply = |content: &str| {
        llm.push_reply(Ok(ChatReply {
            message: json!({ "role": "assistant", "content": content }),
            finish_reason: Some("stop".into()),
            usage: None,
        }));
    };

    let hub = Arc::new(SourceHub::new(vec![fake.clone()]));
    let engine = Arc::new(BuiltinEngine::new(llm.clone()));
    let data_dir = dir.path().join("app_data");
    let svc = Service::with_deps(&data_dir, "0.3.0", clock.clone(), engine, hub).unwrap();
    svc.save_model_settings(dingtalk_mate_core::ModelSaveInput {
        preset_id: Some("ollama".into()),
        base_url: "http://127.0.0.1:11434/v1".into(),
        model: "local-test".into(),
        thinking: Some("default".into()),
        timeout_secs: Some(30),
        api_key: None,
        clear_key: false,
    })
    .unwrap();

    let proj_a = svc
        .save_project(ProjectInput {
            id: None,
            name: "核心订单".into(),
            aliases: vec!["order".into()],
            path: repo_a.to_string_lossy().to_string(),
            notes: String::new(),
        })
        .unwrap();
    let proj_b = svc
        .save_project(ProjectInput {
            id: None,
            name: "外部网关".into(),
            aliases: vec!["api".into()],
            path: repo_b.to_string_lossy().to_string(),
            notes: String::new(),
        })
        .unwrap();
    svc.save_binding(BindingInput {
        id: None,
        source: Some("sim:sec".into()),
        kind: "group".into(),
        target_id: "g_sec".into(),
        target_name: "研发群".into(),
        project_ids: vec![proj_a.id.clone()],
        trigger_mode: None,
        hint: String::new(),
        enabled: true,
    })
    .unwrap();
    svc.save_binding(BindingInput {
        id: None,
        source: Some("sim:sec".into()),
        kind: "direct".into(),
        target_id: "u_lisi".into(),
        target_name: "李四".into(),
        project_ids: vec![proj_a.id.clone()],
        trigger_mode: None,
        hint: String::new(),
        enabled: true,
    })
    .unwrap();

    // 1) H18：群绑定到 proj_a，fallback_all=true，无关项目 proj_b 配了通用别名 "api"；
    //    Stage 1 AI 已明确选定 proj_a，local_hits("api") 不得劫持覆写为 proj_b。
    let mut m_h18 = mk_msg(
        "sim:sec",
        "g_sec",
        "m_h18",
        "u_peer",
        "张三",
        t0 + 1_000,
        "@我 订单接口 api 报 500 帮忙排查",
    );
    m_h18.mentions.me = true;
    fake.push_message(m_h18);
    push_reply(
        &json!({
            "action": "create",
            "intent": "bug",
            "title": "订单接口报错",
            "projectIds": [proj_a.id],
            "needFallback": false,
            "routingMode": "bound",
            "routingReason": "群绑定核心订单"
        })
        .to_string(),
    );
    clock.advance_secs(15);
    assert!(svc.poll_source(true).unwrap());
    let todo_h18 = svc.list_todos().unwrap().into_iter().find(|t| t.msg_id == "m_h18").unwrap();
    assert_eq!(
        todo_h18.project_ids,
        vec![proj_a.id.clone()],
        "H18：通用别名 local_hits 不得劫持 AI 已选定的绑定项目"
    );

    // 2) H17：Stage 1 AI 返回 stop_resolved / 未知 action 且 targetTaskId 不存在，严禁穿透新建 pending 任务
    let mut m_h17_stop = mk_msg(
        "sim:sec",
        "g_sec",
        "m_h17_stop",
        "u_peer",
        "张三",
        t0 + 20_000,
        "@我 没事不用查了",
    );
    m_h17_stop.mentions.me = true;
    fake.push_message(m_h17_stop);
    push_reply(
        &json!({
            "action": "stop_resolved",
            "targetTaskId": "non-existent-id",
            "intent": "general",
            "title": "不用查了",
            "projectIds": [],
            "routingReason": "已解决"
        })
        .to_string(),
    );
    let mut m_h17_bad = mk_msg(
        "sim:sec",
        "g_sec",
        "m_h17_bad",
        "u_peer",
        "张三",
        t0 + 40_000,
        "@我 随便说一句",
    );
    m_h17_bad.mentions.me = true;
    fake.push_message(m_h17_bad);
    push_reply(
        &json!({
            "action": "hallucinated_action",
            "intent": "general",
            "title": "非法动作",
            "projectIds": []
        })
        .to_string(),
    );
    clock.advance_secs(60);
    let _ = svc.poll_source(true).unwrap();
    assert!(
        svc.list_todos()
            .unwrap()
            .iter()
            .all(|t| t.msg_id != "m_h17_stop" && t.msg_id != "m_h17_bad"),
        "H17：目标缺失的 stop_resolved 与未知非法 action 绝不能穿透新建任务"
    );

    // 3) H19：群内原发起人引用旧任务但 @其他同事（!mentions_me && mentions_others），不得复活旧任务
    //    先把 todo_h18 跑到 reviewing
    push_reply("## 定位结论\n已定位。\n## 建议回复\n已查明。");
    assert!(svc.run_one_detection().unwrap());
    let reviewing_h18 = svc.list_todos().unwrap().into_iter().find(|t| t.id == todo_h18.id).unwrap();
    assert_eq!(reviewing_h18.status, "reviewing");

    let mut m_h19 = mk_msg(
        "sim:sec",
        "g_sec",
        "m_h19",
        "u_peer",
        "张三",
        t0 + 90_000,
        "@王五 你顺便也看下这个报错",
    );
    m_h19.mentions.me = false;
    m_h19.mentions.others = true;
    m_h19.quote = Some(dingtalk_mate_core::QuoteRef {
        msg_id: Some("m_h18".into()),
        sender_name: Some("张三".into()),
        text: "订单接口报错".into(),
    });
    fake.push_message(m_h19);
    clock.advance_secs(40);
    let _ = svc.poll_source(true).unwrap();
    let after_h19 = svc.list_todos().unwrap().into_iter().find(|t| t.id == todo_h18.id).unwrap();
    assert_eq!(
        after_h19.status, "reviewing",
        "H19：群内引用旧任务但 @其他同事不应复活/重排 reviewing 任务"
    );

    // 4) H16：同会话因果保序 —— 同事 t_ask 提问，我 t_ask+5s 回复「改好了」；
    //    在 t_ask+6s 轮询时同事消息落入 10s 静默期延迟，我的 Mine 消息必须一并延后而非提前丢弃；
    //    到 t_ask+12s 静默期结束后，先建单紧接着我的「改好了」自动刹车为 stopped！
    let t_ask = clock.now_ms();
    let m_ask = mk_msg(
        "sim:sec",
        "d_sec",
        "m_h16_ask",
        "u_lisi",
        "李四",
        t_ask,
        "导出报表报 500 了帮忙看下",
    );
    let mut m_mine = mk_msg(
        "sim:sec",
        "d_sec",
        "m_h16_mine",
        "me",
        "我",
        t_ask + 5_000,
        "改好了",
    );
    m_mine.is_mine = true;
    fake.push_message(m_ask);
    fake.push_message(m_mine);

    clock.advance_ms(6_000);
    assert!(!svc.poll_source(false).unwrap(), "静默期内同会话批次与 Mine 均应延迟");
    assert!(
        svc.list_todos().unwrap().iter().all(|t| t.msg_id != "m_h16_ask"),
        "静默期内尚未建单"
    );

    push_reply(
        &json!({
            "action": "create",
            "intent": "bug",
            "title": "导出报表报错",
            "projectIds": [proj_a.id],
            "needFallback": false,
            "routingMode": "bound",
            "routingReason": "单聊绑定核心订单"
        })
        .to_string(),
    );
    clock.advance_ms(6_000); // now = t_ask + 12s，静默期已过
    assert!(svc.poll_source(false).unwrap());
    let todo_h16 = svc
        .list_todos()
        .unwrap()
        .into_iter()
        .find(|t| t.msg_id == "m_h16_ask")
        .unwrap();
    assert_eq!(
        todo_h16.status, "stopped",
        "H16：延后一起结算的本人「改好了」必须立即生效并自动刹车，而非被提前丢弃"
    );
    assert!(
        todo_h16.messages.iter().any(|m| m.is_mine && m.content == "改好了"),
        "时间线应包含本人回复"
    );

    // 5) H4：删除项目后撤销既有任务的 AI 目录读权限，不得再读取已删除项目目录
    let m_h4 = mk_msg(
        "sim:sec",
        "d_sec",
        "m_h4",
        "u_lisi",
        "李四",
        clock.now_ms(),
        "再帮我看下另一个订单字段逻辑",
    );
    fake.push_message(m_h4);
    push_reply(
        &json!({
            "action": "create",
            "intent": "field",
            "title": "订单字段查询",
            "projectIds": [proj_a.id],
            "needFallback": false,
            "routingMode": "bound",
            "routingReason": "绑定核心订单"
        })
        .to_string(),
    );
    clock.advance_secs(15);
    assert!(svc.poll_source(true).unwrap());
    let todo_h4 = svc
        .list_todos()
        .unwrap()
        .into_iter()
        .find(|t| t.msg_id == "m_h4")
        .unwrap();
    assert_eq!(todo_h4.status, "pending");

    svc.delete_project(&proj_a.id).unwrap();
    let todo_h4_after = svc
        .list_todos()
        .unwrap()
        .into_iter()
        .find(|t| t.id == todo_h4.id)
        .unwrap();
    assert!(todo_h4_after.project_ids.is_empty());
    assert!(todo_h4_after.project_path.is_empty());
    assert_eq!(
        todo_h4_after.status, "stopped",
        "H4：删除项目后仅挂载该项目的 pending 任务应被撤销并停止"
    );
    assert!(
        !svc.run_one_detection().unwrap(),
        "H4：项目删除后不应再启动 AI 读取已删除的本地目录"
    );
    let _ = proj_b;
}

#[test]
fn review_regressions_multi_project_detecting_cancel_corrupted_model_and_symlink_cache() {
    use dingtalk_mate_core::inference::{ChatReply, ChatRequest, LlmProvider, ReasoningEngine};
    use dingtalk_mate_core::model::ModelSaveInput;
    use std::sync::atomic::AtomicBool;

    let dir = tempfile::tempdir().unwrap();
    let repo_a = dir.path().join("repo_a");
    let repo_b = dir.path().join("repo_b");
    fs::create_dir_all(&repo_a).unwrap();
    fs::create_dir_all(&repo_b).unwrap();
    fs::write(repo_a.join("a.rs"), "pub fn a() {}").unwrap();
    fs::write(repo_b.join("b.rs"), "pub fn b() {}").unwrap();

    let t0 = 1_736_200_000_000i64;
    let clock = Arc::new(VirtualClock::new(t0));
    let fake = Arc::new(FakeSource::new(
        "sim:rev",
        "simulator",
        "模拟平台",
        SelfIdentity {
            id: "me".into(),
            names: vec!["我".into()],
        },
    ));
    fake.add_conversation(ChatConversation {
        source: "sim:rev".into(),
        conv_id: "d_rev".into(),
        kind: ConvKind::Direct,
        title: "王五".into(),
        nick_name: String::new(),
        peer_id: "u_wangwu".into(),
        member_count: 2,
        last_active: t0,
        is_bot: false,
    });

    let provider = Arc::new(MockLlmProvider::from_replies(vec![]));
    let engine = Arc::new(BuiltinEngine::new(provider.clone()));
    let hub = Arc::new(SourceHub::new(vec![fake.clone()]));
    let data_dir = dir.path().join("data");
    let svc = Arc::new(
        Service::with_deps(&data_dir, "0.3.0", clock.clone(), engine, hub).unwrap(),
    );

    let proj_a = svc
        .save_project(ProjectInput {
            id: None,
            name: "项目A".into(),
            aliases: vec![],
            path: repo_a.to_string_lossy().to_string(),
            notes: String::new(),
        })
        .unwrap();
    let proj_b = svc
        .save_project(ProjectInput {
            id: None,
            name: "项目B".into(),
            aliases: vec![],
            path: repo_b.to_string_lossy().to_string(),
            notes: String::new(),
        })
        .unwrap();
    svc.save_binding(BindingInput {
        id: None,
        source: Some("sim:rev".into()),
        kind: "direct".into(),
        target_id: "u_wangwu".into(),
        target_name: "王五".into(),
        project_ids: vec![proj_a.id.clone(), proj_b.id.clone()],
        trigger_mode: None,
        hint: String::new(),
        enabled: true,
    })
    .unwrap();

    // 1) 多项目任务处于 detecting 时删除其中一个项目：必须切回 pending 并由剩余有效项目完成分析，绝不永久卡死在 detecting
    let m1 = mk_msg(
        "sim:rev",
        "d_rev",
        "m_multi_1",
        "u_wangwu",
        "王五",
        clock.now_ms(),
        "请查一下项目A和项目B联动失败的原因",
    );
    fake.push_message(m1);
    provider.push_reply(Ok(ChatReply {
        message: json!({
            "role": "assistant",
            "content": json!({
                "action": "create",
                "intent": "bug",
                "title": "联动失败排查",
                "projectIds": [proj_a.id, proj_b.id],
                "needFallback": false,
                "routingMode": "bound",
                "routingReason": "涉及两个项目"
            })
            .to_string()
        }),
        finish_reason: Some("stop".into()),
        usage: None,
    }));
    clock.advance_secs(15);
    assert!(svc.poll_source(true).unwrap());
    let todo = svc
        .list_todos()
        .unwrap()
        .into_iter()
        .find(|t| t.msg_id == "m_multi_1")
        .unwrap();
    assert_eq!(todo.status, "pending");

    // 模拟在途 detecting 期间删除项目 A（利用 on_progress 回调确保此时任务确已进入 detecting）
    let svc_for_hook = svc.clone();
    let proj_a_id = proj_a.id.clone();
    let deleted_once = Arc::new(AtomicBool::new(false));
    let deleted_clone = deleted_once.clone();
    // 第一次检测期间会先触发工具调用（进 on_progress），我们在回调中删除项目 A 并立即触发取消
    provider.push_reply(Ok(ChatReply {
        message: json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "id": "call_1",
                "type": "function",
                "function": {
                    "name": "list_files",
                    "arguments": json!({"project": "项目A"}).to_string()
                }
            }]
        }),
        finish_reason: Some("tool_calls".into()),
        usage: None,
    }));
    provider.push_reply(Ok(ChatReply {
        message: json!({
            "role": "assistant",
            "content": "## 结论\n已排查\n\n## 建议回复\n已在项目B定位到原因。"
        }),
        finish_reason: Some("stop".into()),
        usage: None,
    }));
    let _ = svc
        .run_one_detection_with_hook(|| {
            if !deleted_clone.swap(true, std::sync::atomic::Ordering::SeqCst) {
                svc_for_hook.delete_project(&proj_a_id).unwrap();
            }
        })
        .unwrap();
    assert!(deleted_once.load(std::sync::atomic::Ordering::SeqCst));
    let after_del = svc
        .list_todos()
        .unwrap()
        .into_iter()
        .find(|t| t.id == todo.id)
        .unwrap();
    assert_eq!(
        after_del.status, "pending",
        "多项目 detecting 任务删掉一个项目后必须重置为 pending 而非永久卡死在 detecting"
    );
    assert_eq!(after_del.project_ids, vec![proj_b.id.clone()]);

    // 下一次检测使用剩余项目 B 正常跑完进入 reviewing
    provider.push_reply(Ok(ChatReply {
        message: json!({
            "role": "assistant",
            "content": "## 结论\n项目B排查完成\n\n## 建议回复\n已核实项目B逻辑。"
        }),
        finish_reason: Some("stop".into()),
        usage: None,
    }));
    assert!(svc.run_one_detection().unwrap());
    let final_todo = svc
        .list_todos()
        .unwrap()
        .into_iter()
        .find(|t| t.id == todo.id)
        .unwrap();
    assert_eq!(final_todo.status, "reviewing");

    // 2) settings['model'] JSON 损坏（fail-closed base_url == ""）后保存新源时仍必须清空旧 API Key
    let saved_init = svc
        .save_model_settings(ModelSaveInput {
            preset_id: Some("deepseek".into()),
            base_url: "https://api.deepseek.com".into(),
            model: "deepseek-chat".into(),
            thinking: Some("default".into()),
            timeout_secs: Some(120),
            api_key: Some("sk-old-secret-123456".into()),
            clear_key: false,
        })
        .unwrap();
    assert!(saved_init.has_key);
    {
        let conn = rusqlite::Connection::open(data_dir.join("dingtalkmate.db")).unwrap();
        conn.execute(
            "UPDATE settings SET value = '{corrupted-json' WHERE key = 'model'",
            [],
        )
        .unwrap();
    }
    let saved_after_corrupt = svc
        .save_model_settings(ModelSaveInput {
            preset_id: Some("compatible".into()),
            base_url: "https://new-gateway.example.com/v1".into(),
            model: "gpt-4o-mini".into(),
            thinking: Some("default".into()),
            timeout_secs: Some(120),
            api_key: None,
            clear_key: false,
        })
        .unwrap();
    assert!(
        !saved_after_corrupt.has_key,
        "旧配置损坏（base_url 为空）保存新源时必须 Fail-Closed 清空旧 API Key"
    );

    // 3) 停机取消打断在途 AI 分诊时：绝不得降级启发式建单，也不得写入 settled_messages 或推进游标
    struct CancellingProvider {
        svc_slot: Arc<std::sync::Mutex<Option<Arc<Service>>>>,
    }
    impl LlmProvider for CancellingProvider {
        fn requires_endpoint_config(&self) -> bool {
            false
        }
        fn chat(
            &self,
            _req: &ChatRequest<'_>,
            _cancel: Option<&AtomicBool>,
        ) -> dingtalk_mate_core::Result<ChatReply> {
            if let Some(svc) = self.svc_slot.lock().unwrap().as_ref() {
                svc.shutdown();
            }
            Err(dingtalk_mate_core::CoreError::cancelled())
        }
        fn probe(
            &self,
            _settings: &dingtalk_mate_core::model::ModelSettings,
            _api_key: &str,
        ) -> dingtalk_mate_core::ModelProbe {
            dingtalk_mate_core::ModelProbe {
                ok: false,
                latency_ms: Some(0),
                message: "stub".into(),
            }
        }
        fn fetch_models(
            &self,
            _base_url: &str,
            _api_key: &str,
        ) -> dingtalk_mate_core::Result<Vec<dingtalk_mate_core::RemoteModelInfo>> {
            Ok(vec![])
        }
    }
    let cancel_slot = Arc::new(std::sync::Mutex::new(None));
    let cancel_provider = Arc::new(CancellingProvider {
        svc_slot: cancel_slot.clone(),
    });
    let cancel_engine: Arc<dyn ReasoningEngine> = Arc::new(BuiltinEngine::new(cancel_provider));
    let t_cancel = 1_736_300_000_000i64;
    let cancel_fake = Arc::new(FakeSource::new(
        "sim:cancel",
        "simulator",
        "模拟平台",
        SelfIdentity {
            id: "me".into(),
            names: vec!["我".into()],
        },
    ));
    cancel_fake.add_conversation(ChatConversation {
        source: "sim:cancel".into(),
        conv_id: "d_c".into(),
        kind: ConvKind::Direct,
        title: "赵六".into(),
        nick_name: String::new(),
        peer_id: "u_zhao".into(),
        member_count: 2,
        last_active: t_cancel,
        is_bot: false,
    });
    let cancel_clock = Arc::new(VirtualClock::new(t_cancel));
    let cancel_data_dir = dir.path().join("cancel_data");
    let cancel_svc = Arc::new(
        Service::with_deps(
            cancel_data_dir.as_path(),
            "0.3.0",
            cancel_clock.clone(),
            cancel_engine,
            Arc::new(SourceHub::new(vec![cancel_fake.clone()])),
        )
        .unwrap(),
    );
    *cancel_slot.lock().unwrap() = Some(cancel_svc.clone());
    let cancel_proj = cancel_svc
        .save_project(ProjectInput {
            id: None,
            name: "取消测试项目".into(),
            aliases: vec!["cancel_alias".into()],
            path: repo_b.to_string_lossy().to_string(),
            notes: String::new(),
        })
        .unwrap();
    let msg_c_time = cancel_clock.now_ms();
    let msg_c = mk_msg(
        "sim:cancel",
        "d_c",
        "m_cancel_1",
        "u_zhao",
        "赵六",
        msg_c_time,
        "帮我排查下单接口偶发超时问题",
    );
    cancel_fake.push_message(msg_c);
    cancel_clock.advance_secs(15);
    let _ = cancel_svc.poll_source(true);
    assert!(
        cancel_svc.list_todos().unwrap().is_empty(),
        "停机取消打断在途 AI 分诊时不得静默降级为启发式新建任务"
    );
    assert!(
        cancel_svc.source_status().cursor_ms.unwrap_or(i64::MAX) <= msg_c_time,
        "L2：停机取消后游标不得越过未结算消息时间戳（cursor={:?}, msg_time={msg_c_time}）",
        cancel_svc.source_status().cursor_ms
    );
    {
        let conn = rusqlite::Connection::open(cancel_data_dir.join("dingtalkmate.db")).unwrap();
        let settled_cnt: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM settled_messages WHERE msg_id = 'm_cancel_1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(settled_cnt, 0, "L2：被取消的消息绝不可写入 settled_messages");
    }
    // 模拟应用重启：用正常 Provider 重新打开同一数据目录，验证 m_cancel_1 可重新被拉起；
    // 同时验证 M3：LLM 返回项目别名（而非 UUID）可正常归一化为真实 Project.id 而非 unassigned。
    let restart_provider = Arc::new(MockLlmProvider::from_replies(vec![Ok(ChatReply {
        message: json!({
            "role": "assistant",
            "content": json!({
                "action": "create",
                "intent": "bug",
                "title": "下单接口超时",
                "projectIds": ["cancel_alias"],
                "needFallback": false,
                "routingMode": "all",
                "routingReason": "匹配取消测试项目别名"
            })
            .to_string()
        }),
        finish_reason: Some("stop".into()),
        usage: None,
    })]));
    let restart_svc = Service::with_deps(
        cancel_data_dir.as_path(),
        "0.3.0",
        cancel_clock.clone(),
        Arc::new(BuiltinEngine::new(restart_provider.clone())),
        Arc::new(SourceHub::new(vec![cancel_fake.clone()])),
    )
    .unwrap();
    assert!(restart_svc.poll_source(true).unwrap());
    let recovered = restart_svc
        .list_todos()
        .unwrap()
        .into_iter()
        .find(|t| t.msg_id == "m_cancel_1")
        .expect("L2：重启后被取消的 m_cancel_1 必须能重新被分诊建单");
    assert_eq!(
        recovered.status, "pending",
        "M3：LLM 返回项目别名时必须归一化为真实项目 ID 而非误标 unassigned/stopped"
    );
    assert_eq!(recovered.project_ids, vec![cancel_proj.id.clone()]);

    // 3.5) M2：项目修改路径后新目录暂不存在时，存量任务分析绝不得静默回退挂载旧 todo.project_path
    let moved_dir = dir.path().join("moved_then_removed_dir");
    fs::create_dir_all(&moved_dir).unwrap();
    restart_svc
        .save_project(ProjectInput {
            id: Some(cancel_proj.id.clone()),
            name: cancel_proj.name.clone(),
            aliases: cancel_proj.aliases.clone(),
            path: moved_dir.to_string_lossy().to_string(),
            notes: String::new(),
        })
        .unwrap();
    fs::remove_dir_all(&moved_dir).unwrap();
    restart_provider.push_reply(Ok(ChatReply {
        message: json!({
            "role": "assistant",
            "content": "## 结论\n不该执行到此处\n\n## 建议回复\n不该执行"
        }),
        finish_reason: Some("stop".into()),
        usage: None,
    }));
    assert!(restart_svc.run_one_detection().unwrap());
    let after_move_fail = restart_svc
        .list_todos()
        .unwrap()
        .into_iter()
        .find(|t| t.id == recovered.id)
        .unwrap();
    assert_eq!(
        after_move_fail.status, "failed",
        "M2：项目新目录不可访问时必须失败报错，绝不可静默回退读取历史 todo.project_path（repo_b）"
    );

    // 4) 钉钉图片白名单：父目录 DingTalk 下的符号链接子目录（如 Cache -> outside）必须被拒绝
    #[cfg(all(unix, feature = "source-dingtalk"))]
    {
        let dt_root = dir.path().join("DingTalkData");
        let acc_dir = dt_root.join("account_1");
        let outside = dir.path().join("victim_home");
        fs::create_dir_all(&acc_dir).unwrap();
        fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, dt_root.join("Cache")).unwrap();
        let roots = dingtalk_mate_core::sources::dingtalk::allowed_image_roots_for(&acc_dir);
        let canon_outside = fs::canonicalize(&outside).unwrap();
        assert!(
            !roots.iter().any(|r| r == &canon_outside || r.starts_with(&canon_outside)),
            "符号链接指向父目录外的 Cache 不得进入图片白名单：{roots:?}"
        );
    }
}

#[test]
fn multi_provider_pool_dual_model_split_and_analyze_disabled_captured_mode() {
    use std::sync::atomic::AtomicBool;
    use dingtalk_mate_core::{
        LlmProvider,
        inference::provider::ChatRequest,
        model::{ModelAllocationInput, ModelProviderSaveInput, ModelSlotRef},
    };

    #[derive(Clone)]
    struct RecordedCall {
        model: String,
        base_url: String,
        api_key: String,
        json_mode: bool,
        tool_names: Vec<String>,
        user_prompt: String,
    }

    struct InspectingProvider {
        calls: Mutex<Vec<RecordedCall>>,
        replies: Mutex<std::collections::VecDeque<dingtalk_mate_core::Result<ChatReply>>>,
    }
    impl InspectingProvider {
        fn new(replies: Vec<dingtalk_mate_core::Result<ChatReply>>) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                replies: Mutex::new(replies.into()),
            }
        }
        fn push_reply(&self, reply: dingtalk_mate_core::Result<ChatReply>) {
            self.replies.lock().unwrap().push_back(reply);
        }
        fn calls(&self) -> Vec<RecordedCall> {
            self.calls.lock().unwrap().clone()
        }
    }
    impl LlmProvider for InspectingProvider {
        fn requires_endpoint_config(&self) -> bool {
            true
        }
        fn chat(
            &self,
            req: &ChatRequest<'_>,
            _cancel: Option<&AtomicBool>,
        ) -> dingtalk_mate_core::Result<ChatReply> {
            let tool_names = req
                .tools
                .iter()
                .filter_map(|t| t.pointer("/function/name").and_then(Value::as_str))
                .map(ToString::to_string)
                .collect();
            let user_prompt = req
                .messages
                .iter()
                .filter(|m| m.get("role").and_then(Value::as_str) == Some("user"))
                .filter_map(|m| m.get("content").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n---\n");
            self.calls.lock().unwrap().push(RecordedCall {
                model: req.settings.model.clone(),
                base_url: req.settings.base_url.clone(),
                api_key: req.api_key.to_string(),
                json_mode: req.json_mode,
                tool_names,
                user_prompt,
            });
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(dingtalk_mate_core::CoreError::msg("mock queue empty")))
        }
        fn probe(
            &self,
            _settings: &dingtalk_mate_core::model::ModelSettings,
            _api_key: &str,
        ) -> dingtalk_mate_core::ModelProbe {
            dingtalk_mate_core::ModelProbe {
                ok: true,
                latency_ms: Some(1),
                message: "ok".into(),
            }
        }
        fn fetch_models(
            &self,
            _base_url: &str,
            _api_key: &str,
        ) -> dingtalk_mate_core::Result<Vec<dingtalk_mate_core::RemoteModelInfo>> {
            Ok(vec![])
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let t0 = 1_736_400_000_000i64;
    let fake = Arc::new(FakeSource::new(
        "sim:dual",
        "simulator",
        "钉钉",
        SelfIdentity {
            id: "me".into(),
            names: vec!["我".into()],
        },
    ));
    fake.add_conversation(ChatConversation {
        source: "sim:dual".into(),
        conv_id: "d_alice".into(),
        kind: ConvKind::Direct,
        title: "产品-林娜".into(),
        nick_name: String::new(),
        peer_id: "u_alice".into(),
        member_count: 2,
        last_active: t0,
        is_bot: false,
    });
    // 明显营销福利广告会话（未绑定项目时必须零成本跳过，不调用 AI）
    fake.add_conversation(ChatConversation {
        source: "sim:dual".into(),
        conv_id: "d_promo_001".into(),
        kind: ConvKind::Direct,
        title: "官方内部福利群".into(),
        nick_name: String::new(),
        peer_id: "u_promo_001".into(),
        member_count: 2,
        last_active: t0,
        is_bot: false,
    });

    let provider = Arc::new(InspectingProvider::new(vec![]));
    let engine: Arc<dyn dingtalk_mate_core::ReasoningEngine> =
        Arc::new(BuiltinEngine::new(provider.clone()));
    let clock = Arc::new(VirtualClock::new(t0));
    let svc = Service::with_deps(
        dir.path().join("data").as_path(),
        "0.4.0",
        clock.clone(),
        engine,
        Arc::new(SourceHub::new(vec![fake.clone()])),
    )
    .unwrap();

    // 0) 初始状态：未配任何就绪模型，轮询必须暂停；且不要求添加本地项目
    let _ = svc.poll_source(true).unwrap();
    let init_st = svc.source_status();
    assert!(init_st.paused);
    assert!(
        init_st
            .pause_reason
            .as_deref()
            .unwrap_or("")
            .contains("任务识别")
    );

    // 1) 新增本机 Ollama 服务商：因为原默认 DeepSeek 无 Key 未就绪，应自动切换 unified 到 Ollama
    let cfg_ollama = svc
        .save_model_provider(ModelProviderSaveInput {
            id: None,
            name: Some("Ollama 本地".into()),
            preset_id: Some("ollama".into()),
            base_url: "http://127.0.0.1:11434/v1".into(),
            models: vec!["qwen3:8b".into()],
            thinking: Some("disabled".into()),
            timeout_secs: Some(90),
            api_key: None,
            clear_key: false,
        })
        .unwrap();
    assert!(cfg_ollama.triage_ready);
    assert!(cfg_ollama.analyze_ready);
    let ollama_id = cfg_ollama
        .providers
        .iter()
        .find(|p| p.preset_id == "ollama")
        .unwrap()
        .id
        .clone();
    assert_eq!(
        cfg_ollama.allocation.unified,
        Some(ModelSlotRef {
            provider_id: ollama_id.clone(),
            model: "qwen3:8b".into(),
        })
    );

    // 2) 新增云端服务商（独立 Key 隔离）并开启高级拆分：任务识别=Ollama，任务分析=暂不启用
    let cfg_cloud = svc
        .save_model_provider(ModelProviderSaveInput {
            id: None,
            name: Some("云端强模型".into()),
            preset_id: Some("deepseek".into()),
            base_url: "https://api.deepseek.com".into(),
            models: vec!["deepseek-chat".into(), "deepseek-reasoner".into()],
            thinking: Some("default".into()),
            timeout_secs: Some(120),
            api_key: Some("sk-cloud-isolated-secret".into()),
            clear_key: false,
        })
        .unwrap();
    let cloud_id = cfg_cloud
        .providers
        .iter()
        .find(|p| p.name == "云端强模型")
        .unwrap()
        .id
        .clone();
    assert!(
        cfg_cloud
            .providers
            .iter()
            .find(|p| p.id == cloud_id)
            .unwrap()
            .has_key
    );
    assert!(
        !cfg_cloud
            .providers
            .iter()
            .find(|p| p.id == ollama_id)
            .unwrap()
            .has_key
    );

    // 切换为「高级设置」且「任务分析 = 暂不启用（None）」
    let cfg_capture_only = svc
        .save_model_allocation(ModelAllocationInput {
            advanced_split: true,
            unified: cfg_cloud.allocation.unified.clone(),
            triage: Some(ModelSlotRef {
                provider_id: ollama_id.clone(),
                model: "qwen3:8b".into(),
            }),
            analyze: Some(None),
        })
        .unwrap();
    assert!(cfg_capture_only.triage_ready);
    assert!(!cfg_capture_only.analyze_enabled);
    assert!(!cfg_capture_only.analyze_ready);

    // 推送一条广告福利消息 + 一条真实提问（注意：当前有 0 个项目！）
    fake.push_message(mk_msg(
        "sim:dual",
        "d_promo_001",
        "m_ad_1",
        "u_promo_001",
        "福利官小美",
        t0 + 1_000,
        "限时特惠，领券下单享好礼",
    ));
    fake.push_message(mk_msg(
        "sim:dual",
        "d_alice",
        "m_cap_1",
        "u_alice",
        "产品-林娜",
        t0 + 2_000,
        "明天下午三点记得同步一下首页改版排期",
    ));
    clock.advance_secs(15);

    // 仅预期 1 次 LLM 调用（营销福利会话已被规则零成本过滤），Stage 1 使用 Ollama + json_mode
    provider.push_reply(Ok(ChatReply {
        message: json!({
            "role": "assistant",
            "content": "<think>这是明确的日程/任务提醒</think>{\"action\":\"create\",\"intent\":\"general\",\"title\":\"明天同步首页改版排期\",\"needsContext\":false,\"routingReason\":\"需要跟进同步排期\"}"
        }),
        finish_reason: Some("stop".into()),
        usage: None,
    }));
    let changed = svc.poll_source(true).unwrap();
    assert!(
        !svc.source_status().paused,
        "零项目场景下只要任务识别模型就绪即可开始监听"
    );
    assert!(changed);

    let todos = svc.list_todos().unwrap();
    assert_eq!(todos.len(), 1);
    let captured = &todos[0];
    assert_eq!(
        captured.status, "captured",
        "任务分析暂不启用时，新任务必须进入 captured（待处理）状态"
    );
    assert!(captured.project_ids.is_empty());
    // 确认 Stage 2 Worker 不会自动分析 captured 任务，且手动 recheck 返回清晰错误
    assert!(!svc.run_one_detection().unwrap());
    let recheck_err = svc.recheck_todo(&captured.id).unwrap_err().to_string();
    assert!(recheck_err.contains("任务分析"));

    // 3) 现在开启「任务分析 = 云端强模型 / deepseek-chat」，实现真正的双模型拆分
    let cfg_split = svc
        .save_model_allocation(ModelAllocationInput {
            advanced_split: true,
            unified: cfg_capture_only.allocation.unified.clone(),
            triage: Some(ModelSlotRef {
                provider_id: ollama_id.clone(),
                model: "qwen3:8b".into(),
            }),
            analyze: Some(Some(ModelSlotRef {
                provider_id: cloud_id.clone(),
                model: "deepseek-chat".into(),
            })),
        })
        .unwrap();
    assert!(cfg_split.triage_ready);
    assert!(cfg_split.analyze_enabled);
    assert!(cfg_split.analyze_ready);

    // 推送一条前文铺垫 + 一条短指代提问，验证：
    // - Stage 1 用 Ollama (qwen3:8b, json_mode=true, api_key="")
    // - 一手 30 分钟原始上下文写入 todo.recent_context 并直传 Stage 2
    // - Stage 2 用云端模型 (deepseek-chat, json_mode=false, api_key="sk-cloud-isolated-secret", tools=[])
    let t_ctx = clock.now_ms();
    fake.push_message(mk_msg(
        "sim:dual",
        "d_alice",
        "m_ctx_prev",
        "u_alice",
        "产品-林娜",
        t_ctx + 1_000,
        "刚才评审说的 t_settlement_batch 对账表，客户要求保留 90 天流水",
    ));
    // 先把 m_ctx_prev 当作背景忽略掉
    clock.advance_secs(15);
    provider.push_reply(Ok(ChatReply {
        message: json!({
            "role": "assistant",
            "content": "{\"action\":\"ignore\",\"intent\":\"chitchat\",\"title\":\"\",\"needsContext\":false}"
        }),
        finish_reason: Some("stop".into()),
        usage: None,
    }));
    let _ = svc.poll_source(true).unwrap();

    let t_q = clock.now_ms();
    fake.push_message(mk_msg(
        "sim:dual",
        "d_alice",
        "m_q_ref",
        "u_alice",
        "产品-林娜",
        t_q + 2_000,
        "这个字段和保留策略怎么回复客户比较稳妥？",
    ));
    clock.advance_secs(15);
    provider.push_reply(Ok(ChatReply {
        message: json!({
            "role": "assistant",
            "content": "{\"action\":\"create\",\"intent\":\"general\",\"title\":\"确认对账表保留策略回复\",\"needsContext\":true,\"contextSummary\":\"涉及对账表保留周期\",\"routingReason\":\"需要拟定回复\"}"
        }),
        finish_reason: Some("stop".into()),
        usage: None,
    }));
    assert!(svc.poll_source(true).unwrap());

    let todo_ref = svc
        .list_todos()
        .unwrap()
        .into_iter()
        .find(|t| t.msg_id == "m_q_ref")
        .expect("should create pending todo");
    assert_eq!(todo_ref.status, "pending");
    assert!(
        todo_ref.recent_context.contains("t_settlement_batch"),
        "一手 30 分钟原始上下文必须完整保留表名，避免小模型摘要丢信息：{:?}",
        todo_ref.recent_context
    );

    // Stage 2 分析：0 项目场景下 tools 必须为空，模型直接基于上下文完成分析
    provider.push_reply(Ok(ChatReply {
        message: json!({
            "role": "assistant",
            "content": "## 结论\n建议先确认 `t_settlement_batch` 历史分区与存储成本后再承诺 90 天保留。\n\n## 建议回复\n收到，关于 t_settlement_batch 对账表 90 天流水保留周期，我先核对下存储策略后给您确认。"
        }),
        finish_reason: Some("stop".into()),
        usage: None,
    }));
    assert!(svc.run_one_detection().unwrap());
    let analyzed = svc
        .list_todos()
        .unwrap()
        .into_iter()
        .find(|t| t.id == todo_ref.id)
        .unwrap();
    assert_eq!(analyzed.status, "reviewing");
    assert!(
        analyzed
            .reply_draft
            .as_deref()
            .unwrap_or("")
            .contains("t_settlement_batch")
    );

    let calls = provider.calls();
    let stage1_call = &calls[calls.len() - 2];
    let stage2_call = &calls[calls.len() - 1];
    assert_eq!(stage1_call.model, "qwen3:8b");
    assert_eq!(stage1_call.base_url, "http://127.0.0.1:11434/v1");
    assert!(stage1_call.json_mode);
    assert!(stage1_call.api_key.is_empty());
    assert!(stage1_call.tool_names.is_empty());

    assert_eq!(stage2_call.model, "deepseek-chat");
    assert_eq!(stage2_call.base_url, "https://api.deepseek.com");
    assert!(!stage2_call.json_mode);
    assert_eq!(stage2_call.api_key, "sk-cloud-isolated-secret");
    assert!(
        stage2_call.tool_names.is_empty(),
        "零项目场景下 Stage 2 严禁暴露本地文件工具：{:?}",
        stage2_call.tool_names
    );
    assert!(
        stage2_call.user_prompt.contains("t_settlement_batch"),
        "Stage 2 user prompt 必须收到一手原始上下文"
    );

    // 4) 跨源修改云端服务商 URL 未提供新 Key 时必须 Fail-Closed 清空旧 Key；删除被分析槽引用的服务商时 analyze 回落为 None
    let cfg_origin_changed = svc
        .save_model_provider(ModelProviderSaveInput {
            id: Some(cloud_id.clone()),
            name: Some("云端强模型".into()),
            preset_id: Some("compatible".into()),
            base_url: "https://other-gateway.example.com/v1".into(),
            models: vec!["deepseek-chat".into()],
            thinking: Some("default".into()),
            timeout_secs: Some(120),
            api_key: None,
            clear_key: false,
        })
        .unwrap();
    assert!(
        !cfg_origin_changed
            .providers
            .iter()
            .find(|p| p.id == cloud_id)
            .unwrap()
            .has_key
    );

    let cfg_after_del = svc.delete_model_provider(&cloud_id).unwrap();
    assert!(
        cfg_after_del.allocation.analyze.is_none(),
        "删除被任务分析引用的服务商后，analyze 必须 Fail-Closed 回退为 None 而非静默切到别的服务商"
    );
    assert!(!cfg_after_del.analyze_enabled);
}

#[test]
fn stage2_on_demand_expand_projects_unlocks_tools_and_writes_back_project_id() {
    use std::sync::atomic::AtomicBool;
    use dingtalk_mate_core::{
        LlmProvider, inference::provider::ChatRequest, model::ModelProviderSaveInput,
    };

    struct ToolTrackingProvider {
        tool_rounds: Mutex<Vec<Vec<String>>>,
        replies: Mutex<std::collections::VecDeque<dingtalk_mate_core::Result<ChatReply>>>,
    }
    impl LlmProvider for ToolTrackingProvider {
        fn requires_endpoint_config(&self) -> bool {
            true
        }
        fn chat(
            &self,
            req: &ChatRequest<'_>,
            _cancel: Option<&AtomicBool>,
        ) -> dingtalk_mate_core::Result<ChatReply> {
            let names = req
                .tools
                .iter()
                .filter_map(|t| t.pointer("/function/name").and_then(Value::as_str))
                .map(ToString::to_string)
                .collect();
            self.tool_rounds.lock().unwrap().push(names);
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(dingtalk_mate_core::CoreError::msg("mock queue empty")))
        }
        fn probe(
            &self,
            _settings: &dingtalk_mate_core::model::ModelSettings,
            _api_key: &str,
        ) -> dingtalk_mate_core::ModelProbe {
            dingtalk_mate_core::ModelProbe {
                ok: true,
                latency_ms: Some(1),
                message: "ok".into(),
            }
        }
        fn fetch_models(
            &self,
            _base_url: &str,
            _api_key: &str,
        ) -> dingtalk_mate_core::Result<Vec<dingtalk_mate_core::RemoteModelInfo>> {
            Ok(vec![])
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let repo_billing = dir.path().join("billing-service");
    fs::create_dir_all(repo_billing.join("src")).unwrap();
    fs::write(
        repo_billing.join("src/invoice.rs"),
        "pub const INVOICE_TAX_RATE_BPS: u32 = 600;\n",
    )
    .unwrap();

    let t0 = 1_736_500_000_000i64;
    let fake = Arc::new(FakeSource::new(
        "sim:expand",
        "simulator",
        "钉钉",
        SelfIdentity {
            id: "me".into(),
            names: vec!["我".into()],
        },
    ));
    fake.add_conversation(ChatConversation {
        source: "sim:expand".into(),
        conv_id: "d_bob".into(),
        kind: ConvKind::Direct,
        title: "财务-周博".into(),
        nick_name: String::new(),
        peer_id: "u_bob".into(),
        member_count: 2,
        last_active: t0,
        is_bot: false,
    });

    let provider = Arc::new(ToolTrackingProvider {
        tool_rounds: Mutex::new(Vec::new()),
        replies: Mutex::new(Vec::new().into()),
    });
    let engine: Arc<dyn dingtalk_mate_core::ReasoningEngine> =
        Arc::new(BuiltinEngine::new(provider.clone()));
    let clock = Arc::new(VirtualClock::new(t0));
    let svc = Service::with_deps(
        dir.path().join("data").as_path(),
        "0.4.0",
        clock.clone(),
        engine,
        Arc::new(SourceHub::new(vec![fake.clone()])),
    )
    .unwrap();

    // 配置本地模型（免 Key）并添加 1 个项目，但故意不绑定 d_bob 会话
    svc.save_model_provider(ModelProviderSaveInput {
        id: None,
        name: Some("本地模型".into()),
        preset_id: Some("ollama".into()),
        base_url: "http://127.0.0.1:11434/v1".into(),
        models: vec!["qwen3:8b".into()],
        thinking: Some("disabled".into()),
        timeout_secs: Some(90),
        api_key: None,
        clear_key: false,
    })
    .unwrap();
    let billing_proj = svc
        .save_project(ProjectInput {
            id: None,
            name: "账单服务".into(),
            aliases: vec!["billing".into()],
            path: repo_billing.to_string_lossy().to_string(),
            notes: "发票与税率计算服务".into(),
        })
        .unwrap();

    fake.push_message(mk_msg(
        "sim:expand",
        "d_bob",
        "m_tax_1",
        "u_bob",
        "财务-周博",
        t0 + 1_000,
        "开票默认税率基点现在代码里配的是多少？",
    ));
    clock.advance_secs(15);

    // Stage 1 纯任务识别：不分配任何项目，直接建 unassigned pending 任务
    provider.replies.lock().unwrap().push_back(Ok(ChatReply {
        message: json!({
            "role": "assistant",
            "content": "{\"action\":\"create\",\"intent\":\"field\",\"title\":\"查询开票默认税率配置\",\"needsContext\":false,\"routingReason\":\"需要核查代码配置\"}"
        }),
        finish_reason: Some("stop".into()),
        usage: None,
    }));
    assert!(svc.poll_source(true).unwrap());

    let todo = svc.list_todos().unwrap().pop().unwrap();
    assert_eq!(todo.status, "pending");
    assert!(todo.project_ids.is_empty());

    // Stage 2：
    // Round 1：仅暴露 expand_projects，模型选择展开项目库
    // Round 2：解锁只读工具后调用 read_file 读取账单服务代码
    // Round 3：输出最终结论与建议回复
    provider.replies.lock().unwrap().push_back(Ok(ChatReply {
        message: json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "id": "call_expand",
                "type": "function",
                "function": {
                    "name": "expand_projects",
                    "arguments": json!({"reason": "需要查阅账单服务中的开票税率常量"}).to_string()
                }
            }]
        }),
        finish_reason: Some("tool_calls".into()),
        usage: None,
    }));
    provider.replies.lock().unwrap().push_back(Ok(ChatReply {
        message: json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "id": "call_read",
                "type": "function",
                "function": {
                    "name": "read_file",
                    "arguments": json!({"project": "账单服务", "path": "src/invoice.rs"}).to_string()
                }
            }]
        }),
        finish_reason: Some("tool_calls".into()),
        usage: None,
    }));
    provider.replies.lock().unwrap().push_back(Ok(ChatReply {
        message: json!({
            "role": "assistant",
            "content": "## 结论\n`账单服务/src/invoice.rs` 中 `INVOICE_TAX_RATE_BPS = 600`（6%）。\n\n## 建议回复\n已核实代码，开票默认税率基点目前配置为 600（即 6%）。"
        }),
        finish_reason: Some("stop".into()),
        usage: None,
    }));

    assert!(svc.run_one_detection().unwrap());
    let done_todo = svc
        .list_todos()
        .unwrap()
        .into_iter()
        .find(|t| t.id == todo.id)
        .unwrap();
    assert_eq!(done_todo.status, "reviewing");
    assert_eq!(
        done_todo.project_ids,
        vec![billing_proj.id],
        "Stage 2 按需展开并读取项目后，必须将命中的项目回写到 todo.project_ids"
    );
    assert_eq!(done_todo.routing_mode, "fallback");

    let rounds = provider.tool_rounds.lock().unwrap().clone();
    // rounds[0] = Stage 1 (empty), rounds[1] = Stage 2 Round 1 ([expand_projects]), rounds[2] = Stage 2 Round 2 (full read-only tools)
    assert_eq!(rounds.len(), 4);
    assert!(rounds[0].is_empty());
    assert_eq!(rounds[1], vec!["expand_projects".to_string()]);
    assert!(rounds[2].contains(&"read_file".to_string()));
    assert!(!rounds[2].contains(&"expand_projects".to_string()));
}

#[test]
fn review_fixes_key_isolation_empty_providers_unassigned_followup_and_h4_revoked() {
    use std::sync::atomic::AtomicBool;
    use dingtalk_mate_core::{
        LlmProvider,
        inference::provider::ChatRequest,
        model::{
            ModelAllocationInput, ModelProbeInput, ModelProviderSaveInput, ModelSaveInput,
            ModelSlotRef,
        },
    };

    struct ProbeAndChatProvider {
        probe_keys: Mutex<Vec<(String, String)>>,
        replies: Mutex<std::collections::VecDeque<dingtalk_mate_core::Result<ChatReply>>>,
    }
    impl LlmProvider for ProbeAndChatProvider {
        fn requires_endpoint_config(&self) -> bool {
            true
        }
        fn chat(
            &self,
            _req: &ChatRequest<'_>,
            _cancel: Option<&AtomicBool>,
        ) -> dingtalk_mate_core::Result<ChatReply> {
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(dingtalk_mate_core::CoreError::msg("mock queue empty")))
        }
        fn probe(
            &self,
            settings: &dingtalk_mate_core::model::ModelSettings,
            api_key: &str,
        ) -> dingtalk_mate_core::ModelProbe {
            self.probe_keys
                .lock()
                .unwrap()
                .push((settings.base_url.clone(), api_key.to_string()));
            dingtalk_mate_core::ModelProbe {
                ok: true,
                latency_ms: Some(1),
                message: "ok".into(),
            }
        }
        fn fetch_models(
            &self,
            _base_url: &str,
            _api_key: &str,
        ) -> dingtalk_mate_core::Result<Vec<dingtalk_mate_core::RemoteModelInfo>> {
            Ok(vec![])
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let repo_a = dir.path().join("repo-billing");
    fs::create_dir_all(&repo_a).unwrap();
    let t0 = 1_736_600_000_000i64;
    let fake = Arc::new(FakeSource::new(
        "sim:rev",
        "simulator",
        "钉钉",
        SelfIdentity {
            id: "me".into(),
            names: vec!["我".into()],
        },
    ));
    fake.add_conversation(ChatConversation {
        source: "sim:rev".into(),
        conv_id: "d_user".into(),
        kind: ConvKind::Direct,
        title: "研发-陈默".into(),
        nick_name: String::new(),
        peer_id: "u_chen".into(),
        member_count: 2,
        last_active: t0,
        is_bot: false,
    });
    let provider = Arc::new(ProbeAndChatProvider {
        probe_keys: Mutex::new(Vec::new()),
        replies: Mutex::new(Vec::new().into()),
    });
    let engine: Arc<dyn dingtalk_mate_core::ReasoningEngine> =
        Arc::new(BuiltinEngine::new(provider.clone()));
    let clock = Arc::new(VirtualClock::new(t0));
    let data_dir = dir.path().join("data");
    let svc = Service::with_deps(
        data_dir.as_path(),
        "0.4.0",
        clock.clone(),
        engine,
        Arc::new(SourceHub::new(vec![fake.clone()])),
    )
    .unwrap();

    // 1) 跨服务商 API Key 严格隔离：default 有 sk-default-key，prov_b 有 sk-b-key 且成为主槽
    svc.save_model_provider(ModelProviderSaveInput {
        id: Some("default".into()),
        name: Some("DeepSeek".into()),
        preset_id: Some("deepseek".into()),
        base_url: "https://api.deepseek.com".into(),
        models: vec!["deepseek-chat".into()],
        thinking: Some("default".into()),
        timeout_secs: Some(120),
        api_key: Some("sk-default-secret".into()),
        clear_key: false,
    })
    .unwrap();
    let cfg_b = svc
        .save_model_provider(ModelProviderSaveInput {
            id: None,
            name: Some("网关 B".into()),
            preset_id: Some("compatible".into()),
            base_url: "https://gateway-b.example.com/v1".into(),
            models: vec!["model-b".into()],
            thinking: Some("default".into()),
            timeout_secs: Some(120),
            api_key: Some("sk-gateway-b-secret".into()),
            clear_key: false,
        })
        .unwrap();
    let prov_b_id = cfg_b
        .providers
        .iter()
        .find(|p| p.name == "网关 B")
        .unwrap()
        .id
        .clone();
    // 切换主槽到 prov_b（同时 sync_legacy_model_row 会把 gateway-b 同步到 settings['model']）
    svc.save_model_allocation(ModelAllocationInput {
        advanced_split: false,
        unified: Some(ModelSlotRef {
            provider_id: prov_b_id.clone(),
            model: "model-b".into(),
        }),
        triage: Some(ModelSlotRef {
            provider_id: "default".into(),
            model: "deepseek-chat".into(),
        }),
        analyze: Some(Some(ModelSlotRef {
            provider_id: prov_b_id.clone(),
            model: "model-b".into(),
        })),
    })
    .unwrap();

    // 1a) probe_model(provider_id: None) 绝不得将 default 的 MODEL_API_KEY 配给 gateway-b！
    let _ = svc.probe_model(ModelProbeInput::default());
    let probed = provider.probe_keys.lock().unwrap().last().cloned().unwrap();
    assert_eq!(probed.0, "https://gateway-b.example.com/v1");
    assert_eq!(
        probed.1, "sk-gateway-b-secret",
        "省略 provider_id 探测主槽时必须读取主槽所属服务商自己的 Key，严禁泄露 default 的 MODEL_API_KEY"
    );

    // 1b) 省略 JSON 中 analyze 字段调用 save_model_allocation 必须保留既有 analyze，而非静默置 None
    let alloc_input: ModelAllocationInput = serde_json::from_value(json!({
        "advancedSplit": false,
        "unified": { "providerId": prov_b_id, "model": "model-b" }
    }))
    .unwrap();
    let after_omitted = svc.save_model_allocation(alloc_input).unwrap();
    assert_eq!(
        after_omitted.allocation.analyze,
        Some(ModelSlotRef {
            provider_id: prov_b_id.clone(),
            model: "model-b".into(),
        })
    );

    // 1c) 旧接口 save_model_settings 传 gateway-b URL + api_key: None 时，必须比对 default 的真实 URL
    // （api.deepseek.com）判定跨源并 Fail-Closed 清空 MODEL_API_KEY，绝不可被 settings['model'] 误导
    let legacy_res = svc
        .save_model_settings(ModelSaveInput {
            preset_id: Some("compatible".into()),
            base_url: "https://gateway-b.example.com/v1".into(),
            model: "model-b".into(),
            thinking: Some("default".into()),
            timeout_secs: Some(120),
            api_key: None,
            clear_key: false,
        })
        .unwrap();
    assert!(
        !legacy_res.has_key,
        "save_model_settings 必须按 default 真实源判定跨源，严禁保留 default 旧 Key 发给 gateway-b"
    );

    // 2) settings['model_config'] = {"providers":[]} 必须 Fail-Closed，不得伪造 api.deepseek.com，
    // 且重新保存服务商后不应残留意料之外的空壳 default 服务商
    {
        let conn = rusqlite::Connection::open(data_dir.join("dingtalkmate.db")).unwrap();
        conn.execute(
            "UPDATE settings SET value = '{\"providers\":[]}' WHERE key = 'model_config'",
            [],
        )
        .unwrap();
    }
    let broken_view = svc.model_config_info();
    assert!(!broken_view.triage_ready);
    assert!(broken_view.providers.is_empty());

    let recovered = svc
        .save_model_provider(ModelProviderSaveInput {
            id: None,
            name: Some("Ollama 恢复".into()),
            preset_id: Some("ollama".into()),
            base_url: "http://127.0.0.1:11434/v1".into(),
            models: vec!["qwen3:8b".into()],
            thinking: Some("disabled".into()),
            timeout_secs: Some(90),
            api_key: None,
            clear_key: false,
        })
        .unwrap();
    assert_eq!(recovered.providers.len(), 1);
    assert!(recovered.triage_ready);

    // 3) 无项目任务（project_ids = []）的后续追问提及项目名时，必须正常归并而不是拆分重复任务
    let proj_billing = svc
        .save_project(ProjectInput {
            id: None,
            name: "账单服务".into(),
            aliases: vec!["billing".into()],
            path: repo_a.to_string_lossy().to_string(),
            notes: String::new(),
        })
        .unwrap();
    fake.push_message(mk_msg(
        "sim:rev",
        "d_user",
        "m_unassigned_1",
        "u_chen",
        "研发-陈默",
        t0 + 1_000,
        "导出报表金额小数位好像不对，帮看下",
    ));
    clock.advance_secs(15);
    provider.replies.lock().unwrap().push_back(Ok(ChatReply {
        message: json!({
            "role": "assistant",
            "content": "{\"action\":\"create\",\"intent\":\"bug\",\"title\":\"导出报表金额小数位异常\",\"needsContext\":false}"
        }),
        finish_reason: Some("stop".into()),
        usage: None,
    }));
    assert!(svc.poll_source(true).unwrap());
    let first_todo = svc.list_todos().unwrap().pop().unwrap();
    assert!(first_todo.project_ids.is_empty());

    // 紧接着 10 秒后对方补充说出项目名「账单服务」：单聊快合并应直接并入 first_todo，绝不拆分成第二条任务
    let t_follow = clock.now_ms();
    fake.push_message(mk_msg(
        "sim:rev",
        "d_user",
        "m_unassigned_2",
        "u_chen",
        "研发-陈默",
        t_follow + 1_000,
        "就是账单服务那边导出的",
    ));
    clock.advance_secs(15);
    let _ = svc.poll_source(true).unwrap();
    let todos_after_follow = svc.list_todos().unwrap();
    assert_eq!(
        todos_after_follow.len(),
        1,
        "无项目任务追问补充项目名时必须归并到原任务，不得被拆分重复建单"
    );
    assert_eq!(todos_after_follow[0].messages.len(), 2);

    // 4) H4：reviewing 任务的唯一关联项目被删除后，必须标记 routing_mode='revoked'，且追问不得自动重排
    svc.set_todo_projects(&first_todo.id, std::slice::from_ref(&proj_billing.id))
        .unwrap();
    svc.recheck_todo(&first_todo.id).unwrap();
    provider.replies.lock().unwrap().push_back(Ok(ChatReply {
        message: json!({
            "role": "assistant",
            "content": "## 结论\n已核对账单服务。\n\n## 建议回复\n已核查账单服务小数位逻辑。"
        }),
        finish_reason: Some("stop".into()),
        usage: None,
    }));
    assert!(svc.run_one_detection().unwrap());
    svc.delete_project(&proj_billing.id).unwrap();
    let revoked_todo = svc
        .list_todos()
        .unwrap()
        .into_iter()
        .find(|t| t.id == first_todo.id)
        .unwrap();
    assert_eq!(revoked_todo.status, "reviewing");
    assert_eq!(revoked_todo.routing_mode, "revoked");

    // 追问到达时：允许静默记入时间线，但绝不可自动重排回 pending 触发 Stage 2
    let t_rev = clock.now_ms();
    fake.push_message(mk_msg(
        "sim:rev",
        "d_user",
        "m_rev_follow",
        "u_chen",
        "研发-陈默",
        t_rev + 1_000,
        "再帮我核对一下精度配置",
    ));
    clock.advance_secs(15);
    provider.replies.lock().unwrap().push_back(Ok(ChatReply {
        message: json!({
            "role": "assistant",
            "content": json!({
                "action": "append",
                "targetTaskId": first_todo.id,
                "intent": "bug",
                "title": ""
            }).to_string()
        }),
        finish_reason: Some("stop".into()),
        usage: None,
    }));
    let _ = svc.poll_source(true).unwrap();
    let after_rev_follow = svc
        .list_todos()
        .unwrap()
        .into_iter()
        .find(|t| t.id == first_todo.id)
        .unwrap();
    assert_eq!(
        after_rev_follow.status, "reviewing",
        "H4：项目被删除标记为 revoked 的 reviewing 任务，追问不得自动重排回 pending"
    );
    assert!(!svc.run_one_detection().unwrap());

    // 5) captured 任务收到 stop_resolved 时应正确置为 stopped
    let ollama_id = recovered.providers[0].id.clone();
    svc.save_model_allocation(ModelAllocationInput {
        advanced_split: true,
        unified: recovered.allocation.unified.clone(),
        triage: Some(ModelSlotRef {
            provider_id: ollama_id,
            model: "qwen3:8b".into(),
        }),
        analyze: Some(None),
    })
    .unwrap();
    let t_cap = clock.now_ms();
    fake.push_message(mk_msg(
        "sim:rev",
        "d_user",
        "m_cap_new",
        "u_chen",
        "研发-陈默",
        t_cap + 1_000,
        "另一个问题：登录验证码收不到，帮看下",
    ));
    clock.advance_secs(15);
    provider.replies.lock().unwrap().push_back(Ok(ChatReply {
        message: json!({
            "role": "assistant",
            "content": "{\"action\":\"create\",\"intent\":\"bug\",\"title\":\"登录验证码收不到\",\"needsContext\":false}"
        }),
        finish_reason: Some("stop".into()),
        usage: None,
    }));
    assert!(svc.poll_source(true).unwrap());
    let cap_todo = svc
        .list_todos()
        .unwrap()
        .into_iter()
        .find(|t| t.msg_id == "m_cap_new")
        .unwrap();
    assert_eq!(cap_todo.status, "captured");

    let t_res = clock.now_ms();
    fake.push_message(mk_msg(
        "sim:rev",
        "d_user",
        "m_cap_resolved",
        "u_chen",
        "研发-陈默",
        t_res + 1_000,
        "刚和运维确认过是运营商网关抖动导致的延迟，登录验证码现在已经正常恢复，这边不用再继续排查了",
    ));
    clock.advance_secs(15);
    provider.replies.lock().unwrap().push_back(Ok(ChatReply {
        message: json!({
            "role": "assistant",
            "content": json!({
                "action": "stop_resolved",
                "targetTaskId": cap_todo.id,
                "routingReason": "对方已自查确认解决"
            }).to_string()
        }),
        finish_reason: Some("stop".into()),
        usage: None,
    }));
    let _ = svc.poll_source(true).unwrap();
    let stopped_cap = svc
        .list_todos()
        .unwrap()
        .into_iter()
        .find(|t| t.id == cap_todo.id)
        .unwrap();
    assert_eq!(
        stopped_cap.status, "stopped",
        "captured 任务收到 stop_resolved 时必须正常转为 stopped"
    );

    // 6) 引用回复一条 captured 任务说已解决时，不得被 quote_fast 短路吞掉，必须经由轻量裁判触发 stop_resolved
    let t_cap2 = clock.now_ms();
    fake.push_message(mk_msg(
        "sim:rev",
        "d_user",
        "m_cap_quote_1",
        "u_chen",
        "研发-陈默",
        t_cap2 + 1_000,
        "导出接口报 502，麻烦帮我看一下",
    ));
    clock.advance_secs(15);
    provider.replies.lock().unwrap().push_back(Ok(ChatReply {
        message: json!({
            "role": "assistant",
            "content": "{\"action\":\"create\",\"intent\":\"bug\",\"title\":\"导出接口报 502\",\"needsContext\":false}"
        }),
        finish_reason: Some("stop".into()),
        usage: None,
    }));
    assert!(svc.poll_source(true).unwrap());
    let cap_quote_todo = svc
        .list_todos()
        .unwrap()
        .into_iter()
        .find(|t| t.msg_id == "m_cap_quote_1")
        .unwrap();
    assert_eq!(cap_quote_todo.status, "captured");

    let t_cap2_q = clock.now_ms();
    let mut quoted_resolved = mk_msg(
        "sim:rev",
        "d_user",
        "m_cap_quote_2",
        "u_chen",
        "研发-陈默",
        t_cap2_q + 1_000,
        "刚查清楚是测试环境重启导致的，现在已恢复不用查了",
    );
    quoted_resolved.quote = Some(mk_quote_ref("m_cap_quote_1", "导出接口报 502，麻烦帮我看一下"));
    fake.push_message(quoted_resolved);
    clock.advance_secs(15);
    provider.replies.lock().unwrap().push_back(Ok(ChatReply {
        message: json!({
            "role": "assistant",
            "content": "{\"action\":\"stop_resolved\",\"reason\":\"对方明确说明已恢复无需排查\"}"
        }),
        finish_reason: Some("stop".into()),
        usage: None,
    }));
    let _ = svc.poll_source(true).unwrap();
    let after_quote_res = svc
        .list_todos()
        .unwrap()
        .into_iter()
        .find(|t| t.id == cap_quote_todo.id)
        .unwrap();
    assert_eq!(
        after_quote_res.status, "stopped",
        "引用回复 captured 任务告知已解决时必须经过裁判转为 stopped，绝不可被 passive_mode 提前短路"
    );

    // 7) 脱敏审计导出必须对 todo.recent_context 中未出现在消息列表里的第三方发言人姓名完成脱敏
    let mut audit_settings = svc.current_settings();
    audit_settings.audit_enabled = true;
    svc.save_settings(audit_settings).unwrap();
    let t_priv = clock.now_ms();
    fake.push_message(mk_msg(
        "sim:rev",
        "d_user",
        "m_priv_ctx",
        "u_third_party",
        "王机密",
        t_priv + 1_000,
        "先同步下测试表 t_secret_order",
    ));
    clock.advance_secs(15);
    provider.replies.lock().unwrap().push_back(Ok(ChatReply {
        message: json!({
            "role": "assistant",
            "content": "{\"action\":\"ignore\",\"intent\":\"chitchat\",\"title\":\"\",\"needsContext\":false}"
        }),
        finish_reason: Some("stop".into()),
        usage: None,
    }));
    let _ = svc.poll_source(true).unwrap();

    let t_priv_q = clock.now_ms();
    fake.push_message(mk_msg(
        "sim:rev",
        "d_user",
        "m_priv_q",
        "u_chen",
        "研发-陈默",
        t_priv_q + 1_000,
        "这个表帮我看下",
    ));
    clock.advance_secs(15);
    provider.replies.lock().unwrap().push_back(Ok(ChatReply {
        message: json!({
            "role": "assistant",
            "content": "{\"action\":\"create\",\"intent\":\"general\",\"title\":\"查看表结构\",\"needsContext\":true}"
        }),
        finish_reason: Some("stop".into()),
        usage: None,
    }));
    assert!(svc.poll_source(true).unwrap());
    let priv_todo = svc
        .list_todos()
        .unwrap()
        .into_iter()
        .find(|t| t.msg_id == "m_priv_q")
        .unwrap();
    assert!(priv_todo.recent_context.contains("王机密"));
    let bundle = dingtalk_mate_core::audit::AuditConversationBundle {
        source: "sim:rev".into(),
        platform_label: "钉钉".into(),
        snapshot_available: false,
        cid: "d_user".into(),
        conv_type: "single".into(),
        title: "研发-陈默".into(),
        other_uid: "u_chen".into(),
        bound_project_names: vec![],
        bound_hint: String::new(),
        messages: vec![],
        todos: vec![priv_todo],
        triage_logs: vec![],
        detection_runs: std::collections::HashMap::new(),
    };
    let exported = dingtalk_mate_core::audit::render_audit_markdown(
        &[bundle],
        &dingtalk_mate_core::audit::RenderAuditOptions {
            title: "脱敏测试",
            days: None,
            since_ms: t0,
            until_ms: clock.now_ms(),
            redact: true,
            redact_projects: true,
            include_bots: false,
            compact: false,
            snapshot_available: false,
            focus_todo_id: None,
            self_names: &["我".into()],
            participant_alias_groups: &[],
            settings: &svc.current_settings(),
            model_settings: &dingtalk_mate_core::model::ModelSettings::default(),
            model_config: None,
            all_projects: &[],
        },
    );
    assert!(
        !exported.markdown.contains("王机密"),
        "脱敏审计导出绝不可泄露 todo.recent_context 中的第三方发言人真实姓名：{}",
        exported.markdown
    );
}

fn mk_quote_ref(msg_id: &str, text: &str) -> dingtalk_mate_core::QuoteRef {
    dingtalk_mate_core::QuoteRef {
        msg_id: Some(msg_id.into()),
        sender_name: Some("研发-陈默".into()),
        text: text.into(),
    }
}

#[test]
fn group_all_trigger_and_unbound_whitelist_end_to_end() {
    use dingtalk_mate_core::{
        ReasoningEngine,
        chat::QuoteRef,
        model::{ModelAllocationInput, ModelProviderSaveInput, ModelSlotRef},
    };

    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("data");
    let t0 = 1_736_600_000_000i64;
    let clock = Arc::new(VirtualClock::new(t0));
    let provider = Arc::new(MockLlmProvider::from_replies([]));
    let engine: Arc<dyn ReasoningEngine> = Arc::new(BuiltinEngine::new(provider.clone()));

    let fake = Arc::new(FakeSource::new(
        "sim:bind",
        "simulator",
        "模拟钉钉",
        SelfIdentity {
            id: "me".into(),
            names: vec!["我".into()],
        },
    ));
    fake.add_conversation(ChatConversation {
        source: "sim:bind".into(),
        conv_id: "g_vip".into(),
        kind: ConvKind::Group,
        title: "华东客户反馈群".into(),
        nick_name: String::new(),
        peer_id: String::new(),
        member_count: 25,
        last_active: t0,
        is_bot: false,
    });
    fake.add_conversation(ChatConversation {
        source: "sim:bind".into(),
        conv_id: "g_unlisted".into(),
        kind: ConvKind::Group,
        title: "周末羽毛球群".into(),
        nick_name: String::new(),
        peer_id: String::new(),
        member_count: 12,
        last_active: t0,
        is_bot: false,
    });
    fake.add_conversation(ChatConversation {
        source: "sim:bind".into(),
        conv_id: "d_unlisted".into(),
        kind: ConvKind::Direct,
        title: "陈工".into(),
        nick_name: String::new(),
        peer_id: "u_chen".into(),
        member_count: 2,
        last_active: t0,
        is_bot: false,
    });

    let svc = Service::with_deps(
        &data_dir,
        "0.4.0",
        clock.clone(),
        engine,
        Arc::new(SourceHub::new(vec![fake.clone()])),
    )
    .unwrap();
    let mut cfg = svc.current_settings();
    cfg.audit_enabled = true;
    svc.save_settings(cfg).unwrap();

    let prov = svc
        .save_model_provider(ModelProviderSaveInput {
            id: Some("default".into()),
            preset_id: Some("deepseek".into()),
            name: Some("DeepSeek".into()),
            base_url: "https://api.deepseek.com".into(),
            models: vec!["deepseek-chat".into()],
            thinking: Some("default".into()),
            timeout_secs: Some(60),
            api_key: Some("sk-bind-test".into()),
            clear_key: false,
        })
        .unwrap();
    let pid = prov
        .providers
        .iter()
        .find(|p| p.id == "default")
        .unwrap()
        .id
        .clone();
    svc.save_model_allocation(ModelAllocationInput {
        advanced_split: true,
        unified: None,
        triage: Some(ModelSlotRef {
            provider_id: pid,
            model: "deepseek-chat".into(),
        }),
        analyze: Some(None),
    })
    .unwrap();

    let vip_binding = svc
        .save_binding(BindingInput {
            id: None,
            source: Some("sim:bind".into()),
            kind: "group".into(),
            target_id: "g_vip".into(),
            target_name: "华东客户反馈群".into(),
            project_ids: vec![],
            trigger_mode: Some("all".into()),
            hint: "VIP客户反馈群".into(),
            enabled: true,
        })
        .unwrap();
    assert_eq!(vip_binding.trigger_mode, "all");
    assert!(vip_binding.project_ids.is_empty());

    let t1 = clock.now_ms() + 1_000;
    fake.push_message(mk_msg(
        "sim:bind",
        "g_vip",
        "m_vip_1",
        "u_cust_a",
        "客户A",
        t1,
        "下单提交报 500，单号 SO001 麻烦看下",
    ));
    clock.advance_secs(15);
    provider.push_reply(Ok(ChatReply {
        message: json!({
            "role": "assistant",
            "content": "{\"action\":\"create\",\"intent\":\"bug\",\"title\":\"客户A反馈下单报500\",\"needsContext\":false}"
        }),
        finish_reason: Some("stop".into()),
        usage: None,
    }));
    assert!(svc.poll_source(true).unwrap());

    clock.advance_secs(120);
    let t2 = clock.now_ms() + 1_000;
    fake.push_message(mk_msg(
        "sim:bind",
        "g_vip",
        "m_vip_2",
        "u_cust_b",
        "客户B",
        t2,
        "导出月结账单页面一直转圈超时",
    ));
    clock.advance_secs(15);
    provider.push_reply(Ok(ChatReply {
        message: json!({
            "role": "assistant",
            "content": "{\"action\":\"create\",\"intent\":\"bug\",\"title\":\"客户B反馈导出账单超时\",\"needsContext\":false}"
        }),
        finish_reason: Some("stop".into()),
        usage: None,
    }));
    assert!(svc.poll_source(true).unwrap());
    let todos_vip = svc.list_todos().unwrap();
    let t_vip_1 = todos_vip.iter().find(|t| t.msg_id == "m_vip_1").unwrap().clone();
    let t_vip_2 = todos_vip.iter().find(|t| t.msg_id == "m_vip_2").unwrap().clone();
    assert_eq!(t_vip_1.trigger, "group_all");
    assert_eq!(t_vip_2.trigger, "group_all");

    let calls_before_at_other = provider.recorded_requests().len();
    let mut at_other = mk_msg(
        "sim:bind",
        "g_vip",
        "m_vip_at_other",
        "u_colleague",
        "实施老周",
        clock.now_ms() + 1_000,
        "@小王 预发环境配置推完了吗",
    );
    at_other.mentions.others = true;
    fake.push_message(at_other);
    clock.advance_secs(15);
    let _ = svc.poll_source(true).unwrap();
    assert_eq!(
        provider.recorded_requests().len(),
        calls_before_at_other,
        "全消息群中明确 @他人 且未 @我 的消息必须规则层直接跳过"
    );

    let calls_before_ack = provider.recorded_requests().len();
    fake.push_message(mk_msg(
        "sim:bind",
        "g_vip",
        "m_vip_short_ack",
        "u_other_member",
        "客户C",
        clock.now_ms() + 1_000,
        "明白了，辛苦了",
    ));
    clock.advance_secs(15);
    let _ = svc.poll_source(true).unwrap();
    assert_eq!(
        provider.recorded_requests().len(),
        calls_before_ack,
        "全消息群中纯短确认回执必须在规则层拦截，不得消耗识别模型"
    );
    assert!(
        !svc.list_todos()
            .unwrap()
            .iter()
            .any(|t| t.msg_id == "m_vip_short_ack")
    );

    let mut q_resolve = mk_msg(
        "sim:bind",
        "g_vip",
        "m_vip_quote_done",
        "u_cust_b",
        "客户B",
        clock.now_ms() + 1_000,
        "刚才刷新重试已经恢复正常了，不用排查了谢谢",
    );
    q_resolve.quote = Some(QuoteRef {
        msg_id: Some("m_vip_1".into()),
        sender_name: Some("客户A".into()),
        text: "下单提交报 500".into(),
    });
    fake.push_message(q_resolve);
    clock.advance_secs(15);
    provider.push_reply(Ok(ChatReply {
        message: json!({
            "role": "assistant",
            "content": "{\"action\":\"stop_resolved\",\"reason\":\"客户确认已恢复不用查了\"}"
        }),
        finish_reason: Some("stop".into()),
        usage: None,
    }));
    let _ = svc.poll_source(true).unwrap();
    let t_vip_1_after = svc
        .list_todos()
        .unwrap()
        .into_iter()
        .find(|t| t.id == t_vip_1.id)
        .unwrap();
    assert_eq!(t_vip_1_after.status, "stopped");

    let t_chen_1 = clock.now_ms() + 1_000;
    fake.push_message(mk_msg(
        "sim:bind",
        "d_unlisted",
        "m_chen_1",
        "u_chen",
        "陈工",
        t_chen_1,
        "退款回调接口偶发超时帮看下",
    ));
    clock.advance_secs(15);
    provider.push_reply(Ok(ChatReply {
        message: json!({
            "role": "assistant",
            "content": "{\"action\":\"create\",\"intent\":\"bug\",\"title\":\"退款回调偶发超时\",\"needsContext\":false}"
        }),
        finish_reason: Some("stop".into()),
        usage: None,
    }));
    assert!(svc.poll_source(true).unwrap());
    let chen_todo = svc
        .list_todos()
        .unwrap()
        .into_iter()
        .find(|t| t.msg_id == "m_chen_1")
        .unwrap();

    let mut wl_settings = svc.current_settings();
    wl_settings.auto_recognize_unbound = false;
    svc.save_settings(wl_settings).unwrap();

    let calls_before_wl = provider.recorded_requests().len();
    let mut unlisted_at_me = mk_msg(
        "sim:bind",
        "g_unlisted",
        "m_unlisted_g",
        "u_friend",
        "球友",
        clock.now_ms() + 1_000,
        "@我 周六打球场地帮订一下",
    );
    unlisted_at_me.mentions.me = true;
    fake.push_message(unlisted_at_me);
    fake.push_message(mk_msg(
        "sim:bind",
        "d_unlisted",
        "m_unlisted_d",
        "u_chen",
        "陈工",
        clock.now_ms() + 2_000,
        "另外帮查一下对账脚本今天怎么没跑",
    ));
    clock.advance_secs(15);
    let _ = svc.poll_source(true).unwrap();
    assert_eq!(
        provider.recorded_requests().len(),
        calls_before_wl,
        "白名单模式下未关联群与未关联单聊不得调用模型"
    );
    assert!(
        !svc.list_todos()
            .unwrap()
            .iter()
            .any(|t| t.msg_id == "m_unlisted_g" || t.msg_id == "m_unlisted_d")
    );

    let mut q_new_topic = mk_msg(
        "sim:bind",
        "d_unlisted",
        "m_chen_q_new",
        "u_chen",
        "陈工",
        clock.now_ms() + 1_000,
        "对了顺便帮我查下另一个完全无关的短信模板问题",
    );
    q_new_topic.quote = Some(QuoteRef {
        msg_id: Some("m_chen_1".into()),
        sender_name: Some("陈工".into()),
        text: "退款回调接口偶发超时".into(),
    });
    fake.push_message(q_new_topic);
    clock.advance_secs(15);
    provider.push_reply(Ok(ChatReply {
        message: json!({
            "role": "assistant",
            "content": "{\"action\":\"new_task\",\"reason\":\"完全不同的新话题\"}"
        }),
        finish_reason: Some("stop".into()),
        usage: None,
    }));
    let _ = svc.poll_source(true).unwrap();
    assert!(
        !svc.list_todos()
            .unwrap()
            .iter()
            .any(|t| t.msg_id == "m_chen_q_new"),
        "白名单模式下引用旧任务切新话题绝不可借机新建任务"
    );

    let mut q_stop = mk_msg(
        "sim:bind",
        "d_unlisted",
        "m_chen_q_stop",
        "u_chen",
        "陈工",
        clock.now_ms() + 2_000,
        "刚才三方支付网关抖动恢复了，这个退款超时不用查了",
    );
    q_stop.quote = Some(QuoteRef {
        msg_id: Some("m_chen_1".into()),
        sender_name: Some("陈工".into()),
        text: "退款回调接口偶发超时".into(),
    });
    fake.push_message(q_stop);
    clock.advance_secs(15);
    provider.push_reply(Ok(ChatReply {
        message: json!({
            "role": "assistant",
            "content": "{\"action\":\"stop_resolved\",\"reason\":\"发送人告知已恢复不用查了\"}"
        }),
        finish_reason: Some("stop".into()),
        usage: None,
    }));
    let _ = svc.poll_source(true).unwrap();
    let chen_after = svc
        .list_todos()
        .unwrap()
        .into_iter()
        .find(|t| t.id == chen_todo.id)
        .unwrap();
    assert_eq!(
        chen_after.status, "stopped",
        "白名单模式下已有未完成任务的引用收尾仍应正常完成闭环"
    );
}
