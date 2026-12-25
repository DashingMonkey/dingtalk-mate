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
fn assert_chat_source_contract(
    source: &dyn ChatSource,
    conv_id: &str,
    active_msg_ids: (&str, &str),
    recalled_msg_id: &str,
    t0: i64,
    outside_img: &Path,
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

    // 5) Fail-Closed 图片白名单：白名单外图片绝不被暴露
    let outside_str = outside_img.to_string_lossy().to_string();
    for m in &all {
        assert!(
            !m.images.iter().any(|p| p == &outside_str),
            "白名单外图片绝不应出现在归一化消息中"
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
    let m2 = mk_msg("sim:wechat", "room@chatroom", "wx_2", "wxid_a", "张三", t0 + 5_000, "第二条");
    let m3 = mk_msg("sim:wechat", "room@chatroom", "wx_3", "wxid_a", "张三", t0 + 8_000, "待撤回");
    fake.push_message(m1.clone());
    fake.push_message(m2.clone());
    fake.push_message(m3.clone());
    fake.recall("room@chatroom", "wx_3");

    assert_chat_source_contract(&fake, "room@chatroom", ("wx_1", "wx_2"), "wx_3", t0, &bad_img);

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

    assert_chat_source_contract(&push, "room@chatroom", ("wx_1", "wx_2"), "wx_3", t0, &bad_img);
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
    fs::create_dir_all(account_dir.join("DBFiles")).unwrap();
    let salt = "contract-salt";
    let my_uid = 1000i64;
    fs::write(
        account_dir.join("user_config"),
        base64::engine::general_purpose::STANDARD.encode(format!("{{\"salt\":\"{salt}\"}}")),
    )
    .unwrap();

    let outside_img = dir.path().join("outside.png");
    fs::write(&outside_img, b"\x89PNG\r\n\x1a\n0000").unwrap();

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
        let img_json = json!({
            "text": "带图消息",
            "attachments": [{
                "type": 2,
                "extension": { "blurredPath": outside_img.to_string_lossy().to_string() }
            }]
        })
        .to_string();
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (101, 'g_contract', 2000, ?1, 2, ?2, 0, '{}', '[]', 0)",
            params![t0 + 1_000, img_json],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tbmsg_000 VALUES (102, 'g_contract', 2000, ?1, 1, '{\"text\":\"第二条\"}', 0, '{}', '[]', 0)",
            params![t0 + 5_000],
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

    assert_chat_source_contract(&dt, "g_contract", ("101", "102"), "103", t0, &outside_img);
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
    svc.save_project(ProjectInput {
        id: None,
        name: "测试项目".into(),
        aliases: vec![],
        path: dir.path().to_string_lossy().to_string(),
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
