//! 通用聊天数据源（`ChatSource`）与单次只读会话（`SourceSession`）抽象。

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    chat::model::{ChatConversation, ChatMessage, ConvKind, MsgRef, SelfIdentity},
    error::Result,
};

/// 声明数据源支持的可选能力，供管线与审计模块按能力裁剪逻辑。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceCaps {
    pub recall_lookup: bool,
    pub history_query: bool,
    pub images: bool,
    pub mentions_me: bool,
    pub quote_ref: bool,
    pub participant_aliases: bool,
}

/// 单个数据源实例配置（对应 `Settings.sources` 列表中的一项）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceConfig {
    /// 唯一实例 ID，如 `dingtalk:main`、`wechat:default`、`bridge:local`。
    pub id: String,
    /// 平台标识：`dingtalk` | `wechat` | `bridge` | `sim`。
    pub platform: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_poll_interval")]
    pub poll_interval_secs: u64,
    /// 平台专属参数（由各适配器自行解析，例如钉钉的 `dir` / `uid`）。
    #[serde(default)]
    pub options: Value,
}

fn default_true() -> bool {
    true
}

fn default_poll_interval() -> u64 {
    5
}

impl SourceConfig {
    pub fn default_dingtalk(dir: &str, uid: &str, poll_interval_secs: u64) -> Self {
        Self {
            id: crate::chat::DEFAULT_DINGTALK_SOURCE_ID.to_string(),
            platform: "dingtalk".to_string(),
            enabled: true,
            poll_interval_secs: poll_interval_secs.clamp(3, 120),
            options: serde_json::json!({
                "dir": dir.trim(),
                "uid": uid.trim(),
            }),
        }
    }

    pub fn option_str(&self, key: &str) -> String {
        self.options
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string()
    }
}

/// 数据源统计快照。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceStats {
    pub message_count: i64,
    pub latest_message_at: i64,
}

/// 数据源解析到的运行期元信息（用于向前端展示状态，兼容钉钉 `dir`/`version`/`uid`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceMeta {
    pub configured: bool,
    pub dir: Option<String>,
    pub version: Option<String>,
    pub uid: Option<String>,
}

/// 数据源批量查询最新本地图片缓存的结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LatestImagesBatch {
    pub images: HashMap<MsgRef, Vec<String>>,
    /// 是否检测到缓存表已写入新路径但本地磁盘文件尚未落盘/仍为空（此时不应固化缓存指纹，等待后续重试）。
    pub has_unready_files: bool,
}

/// 审计批量导出中的单个会话活跃度统计。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceConvActivity {
    pub source: String,
    pub conv_id: String,
    pub kind: ConvKind,
    pub title: String,
    pub peer_id: String,
    pub message_count: i64,
    pub my_message_count: i64,
    pub last_message_at: i64,
}

/// 单次只读数据访问会话；Drop 时由各实现负责释放句柄并清理临时明文快照。
pub trait SourceSession {
    fn me(&self) -> SelfIdentity;
    fn conversations(&self) -> Result<Vec<ChatConversation>>;
    fn conversation(&self, conv_id: &str) -> Result<Option<ChatConversation>>;
    fn fetch_since(&self, cursor_ms: i64, limit: usize) -> Result<Vec<ChatMessage>>;
    fn history(
        &self,
        conv_id: &str,
        since_ms: i64,
        until_ms: i64,
        limit: usize,
    ) -> Result<Vec<ChatMessage>>;
    fn recent_before(
        &self,
        conv_id: &str,
        before_or_at_ms: i64,
        window_ms: i64,
        limit: usize,
    ) -> Result<Vec<ChatMessage>>;
    fn recalled(&self, _refs: &[MsgRef]) -> Result<HashSet<MsgRef>> {
        Ok(HashSet::new())
    }
    /// 当前会话本地图片缓存索引的轻量指纹（未变化时可直接跳过近期任务的静默高清升级扫描）。
    fn image_cache_fingerprint(&self) -> Option<String> {
        None
    }
    /// 批量查询指定 `(消息引用, 该消息自身已存图片路径)` 在当前数据源本地缓存中的最新图片路径（用于模糊预览图静默升级高清或延迟落盘补图）。
    fn latest_images_for(
        &self,
        _candidates: &[(MsgRef, Vec<String>)],
    ) -> Result<LatestImagesBatch> {
        Ok(LatestImagesBatch::default())
    }
    fn participant_aliases(&self, _user_ids: &HashSet<String>) -> Vec<Vec<String>> {
        Vec::new()
    }
    fn active_conversations_since(
        &self,
        since_ms: i64,
        include_bots: bool,
    ) -> Result<Vec<SourceConvActivity>>;
    fn messages_for_convs_in_range(
        &self,
        conv_ids: &[String],
        since_ms: i64,
        until_ms: i64,
    ) -> Result<HashMap<String, Vec<ChatMessage>>>;
    fn stats(&self) -> Result<SourceStats> {
        Ok(SourceStats::default())
    }
    /// 当前会话允许读取多模态图片的规范化根目录白名单（Fail-Closed）。
    fn allowed_image_roots(&self) -> Vec<PathBuf> {
        Vec::new()
    }
}

/// 聊天数据源适配器契约：钉钉本地库、微信桥接、推送缓存源与内存模拟器均实现本 Trait。
pub trait ChatSource: Send + Sync {
    fn id(&self) -> &str;
    fn platform(&self) -> &str;
    /// 注入到提示词中的平台中文名（如 "钉钉"、"微信"）。
    fn platform_label(&self) -> &str;
    fn capabilities(&self) -> SourceCaps;
    /// 返回当前数据源元信息（目录、版本、账号 ID 等）及最新变化指纹。
    fn inspect_fingerprint(&self) -> Result<(SourceMeta, Option<String>)>;
    /// 打开一次只读访问会话。
    fn open(&self) -> Result<Box<dyn SourceSession + '_>>;
    /// 打开用于审计复盘导出的独立只读会话（避免与主轮询临时文件冲突）。
    fn open_for_audit(&self) -> Result<Box<dyn SourceSession + '_>> {
        self.open()
    }
    /// 仅拉取会话目录（群聊与联系人列表），不读取聊天消息正文、不推进游标。
    /// 默认复用 `open()?.conversations()`；分库适配器可仅解密联系人与会话库。
    fn list_conversations_only(&self) -> Result<(SourceMeta, Vec<ChatConversation>)> {
        let (meta, _) = self.inspect_fingerprint()?;
        let session = self.open()?;
        let conversations = session.conversations()?;
        Ok((meta, conversations))
    }
    /// 返回已解析的允许读取图片根目录白名单（供分析阶段二次校验，Fail-Closed）。
    fn allowed_image_roots(&self) -> Vec<PathBuf> {
        Vec::new()
    }
    /// 启动或退出时清理临时明文快照等副产物。
    fn cleanup(&self) {}
}
