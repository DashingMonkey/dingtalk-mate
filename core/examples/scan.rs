//! 本机钉钉数据只读诊断：解析账号、解密快照、统计会话与最近消息。
//! 用法：cargo run -p dingtalk-mate-core --example scan

use std::path::PathBuf;

use chrono::{Local, TimeZone};
use dingtalk_mate_core::dingtalk::{
    account, crypto,
    snapshot::{Snapshot, build_snapshot},
};

struct TempSnapshotGuard {
    path: PathBuf,
}

impl Drop for TempSnapshotGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        for suffix in ["-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(crypto::append_suffix(&self.path, suffix));
        }
    }
}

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
    // 先清理历史可能残留的明文快照文件
    if let Ok(entries) = std::fs::read_dir(&out_dir) {
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with("dingtalk_") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    let info = match build_snapshot(&dir, &uid, &out_dir) {
        Ok(info) => {
            println!(
                "解密成功：{}（{} 字节，WAL 帧 {}，耗时 {} ms）",
                info.path.display(),
                info.size,
                info.wal_frames,
                info.duration_ms
            );
            info
        }
        Err(err) => {
            eprintln!("解密失败：{err}");
            return;
        }
    };
    // RAII 守卫在 Snapshot 释放后自动删除明文快照及 WAL/SHM 边车文件
    let _guard = TempSnapshotGuard {
        path: info.path.clone(),
    };
    let snap = match Snapshot::open(&info.path, uid.parse().unwrap_or(0)) {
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
        let conv_type = snap
            .conversation(&m.cid)
            .map(|c| c.conv_type.as_str())
            .unwrap_or("unknown");
        println!(
            "  [{}] {} | mention={} | len={} chars",
            conv_type,
            fmt_ms(m.created_at),
            m.mentions_me,
            m.text.chars().count()
        );
    }
}
