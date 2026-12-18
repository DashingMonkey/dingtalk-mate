//! 本机钉钉数据只读诊断：解析账号、解密快照、统计会话与最近消息。
//! 用法：cargo run -p dingtalk-mate-core --example scan

use std::path::PathBuf;

use chrono::{Local, TimeZone};
use dingtalk_mate_core::dingtalk::{
    account,
    snapshot::{Snapshot, build_snapshot},
};

fn fmt_ms(ms: i64) -> String {
    Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|| "-".into())
}

fn main() {
    let accounts = account::discover_accounts();
    println!("发现 {} 个钉钉账号目录：", accounts.len());
    for a in &accounts {
        println!("  - {} ({}) dir={}", a.dir_name, a.version, a.dir);
    }
    let dir = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .or_else(|| accounts.first().map(|a| PathBuf::from(&a.dir)));
    let Some(dir) = dir else {
        eprintln!("未找到钉钉账号目录");
        return;
    };
    println!("使用账号目录：{}", dir.display());
    let Some(uid) = account::resolve_uid(&dir, "") else {
        eprintln!("无法解析 UID（密钥不匹配）");
        return;
    };
    println!("解析到 UID：{uid}");

    let out_dir = std::env::temp_dir().join("dingtalkmate-scan");
    match build_snapshot(&dir, &uid, &out_dir) {
        Ok(info) => println!(
            "解密成功：{}（{} 字节，WAL 帧 {}，耗时 {} ms）",
            info.path.display(),
            info.size,
            info.wal_frames,
            info.duration_ms
        ),
        Err(err) => {
            eprintln!("解密失败：{err}");
            return;
        }
    }

    let snap_path = out_dir.join(
        std::fs::read_dir(&out_dir)
            .unwrap()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                if name.starts_with("dingtalk_") && name.ends_with(".db") {
                    e.metadata().ok().map(|m| (name, m.modified().ok()))
                } else {
                    None
                }
            })
            .max_by_key(|(_, t)| *t)
            .map(|(n, _)| n)
            .unwrap_or_default(),
    );
    let snap = match Snapshot::open(&snap_path, uid.parse().unwrap_or(0)) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("打开快照失败：{err}");
            return;
        }
    };
    let (total, latest) = snap.stats();
    let groups = snap
        .conversations
        .iter()
        .filter(|c| c.conv_type == "group")
        .count();
    let singles = snap.conversations.len() - groups;
    println!(
        "快照：{} 个会话（群 {} / 单聊 {}），{} 条消息，最新消息时间 {}",
        snap.conversations.len(),
        groups,
        singles,
        total,
        fmt_ms(latest)
    );

    let since = latest.saturating_sub(24 * 3600 * 1000);
    let messages = snap.fetch_messages(since).unwrap_or_default();
    let mentions = messages
        .iter()
        .filter(|m| m.mentions_me && !m.is_mine && !m.is_system)
        .count();
    let singles_msgs = messages
        .iter()
        .filter(|m| {
            snap.conversation(&m.cid)
                .map(|c| c.conv_type == "single")
                .unwrap_or(false)
                && !m.is_mine
                && !m.is_system
        })
        .count();
    println!(
        "最近 24 小时：{} 条消息，@我 {} 条，单聊收到 {} 条",
        messages.len(),
        mentions,
        singles_msgs
    );
    for m in messages.iter().rev().take(5) {
        let conv = snap
            .conversation(&m.cid)
            .map(|c| c.title.clone())
            .unwrap_or_default();
        let text: String = m.text.chars().take(36).collect();
        println!(
            "  [{}] {} {}：{}",
            conv,
            m.sender_name,
            fmt_ms(m.created_at),
            text.replace('\n', " ")
        );
    }
}
