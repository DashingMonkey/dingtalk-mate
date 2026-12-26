//! 多数据源调度中心（`SourceHub`）：统一管理多个 `ChatSource` 实例、元信息键名与图片白名单。

use std::{
    path::PathBuf,
    sync::{Arc, RwLock},
};

use crate::{
    chat::{ChatSource, DEFAULT_DINGTALK_SOURCE_ID, SourceSession},
    error::{CoreError, Result},
};

/// 按数据源实例 ID 生成隔离的 `meta` 表键名。
pub fn cursor_meta_key(source_id: &str) -> String {
    format!("cursor_ms:{source_id}")
}

/// 手动重置游标时记录的下界（防止 5s 回看重叠窗口捞回显式重置之前的旧消息）。
pub fn cursor_floor_meta_key(source_id: &str) -> String {
    format!("cursor_floor_ms:{source_id}")
}

pub fn fingerprint_meta_key(source_id: &str) -> String {
    format!("source_fingerprint:{source_id}")
}

pub fn status_meta_key(source_id: &str) -> String {
    format!("source_status:{source_id}")
}

pub fn self_names_meta_key(source_id: &str) -> String {
    format!("cached_self_names:{source_id}")
}

pub fn resolved_meta_key(source_id: &str) -> String {
    format!("resolved_account:{source_id}")
}

/// 管理当前进程中注册的全部聊天数据源实例。
#[derive(Default)]
pub struct SourceHub {
    sources: RwLock<Vec<Arc<dyn ChatSource>>>,
}

impl SourceHub {
    pub fn new(sources: Vec<Arc<dyn ChatSource>>) -> Self {
        Self {
            sources: RwLock::new(sources),
        }
    }

    /// 注册或按 `id` 替换数据源实例。
    pub fn register(&self, source: Arc<dyn ChatSource>) {
        let mut guard = self.sources.write().unwrap_or_else(|p| p.into_inner());
        if let Some(slot) = guard.iter_mut().find(|s| s.id() == source.id()) {
            *slot = source;
        } else {
            guard.push(source);
        }
    }

    pub fn remove(&self, source_id: &str) -> Option<Arc<dyn ChatSource>> {
        let mut guard = self.sources.write().unwrap_or_else(|p| p.into_inner());
        let pos = guard.iter().position(|s| s.id() == source_id)?;
        Some(guard.remove(pos))
    }

    pub fn get(&self, source_id: &str) -> Option<Arc<dyn ChatSource>> {
        let guard = self.sources.read().unwrap_or_else(|p| p.into_inner());
        guard.iter().find(|s| s.id() == source_id).cloned()
    }

    /// 返回主数据源（优先 `dingtalk:main`，否则第一个已注册源）。
    pub fn primary(&self) -> Option<Arc<dyn ChatSource>> {
        let guard = self.sources.read().unwrap_or_else(|p| p.into_inner());
        guard
            .iter()
            .find(|s| s.id() == DEFAULT_DINGTALK_SOURCE_ID)
            .or_else(|| guard.first())
            .cloned()
    }

    pub fn all(&self) -> Vec<Arc<dyn ChatSource>> {
        self.sources
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn ids(&self) -> Vec<String> {
        self.sources
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|s| s.id().to_string())
            .collect()
    }

    pub fn platform_label(&self, source_id: &str) -> String {
        self.get(source_id)
            .map(|s| s.platform_label().to_string())
            .unwrap_or_else(|| "聊天软件".to_string())
    }

    pub fn allowed_image_roots(&self, source_id: &str) -> Vec<PathBuf> {
        self.get(source_id)
            .map(|s| s.allowed_image_roots())
            .unwrap_or_default()
    }

    pub fn with_audit_session<T, F>(&self, source_id: &str, f: F) -> Result<T>
    where
        F: FnOnce(&dyn SourceSession) -> Result<T>,
    {
        let src = self
            .get(source_id)
            .ok_or_else(|| CoreError::msg(format!("未找到数据源：{source_id}")))?;
        let session = src.open_for_audit()?;
        f(session.as_ref())
    }

    pub fn cleanup_all(&self) {
        for src in self.all() {
            src.cleanup();
        }
    }
}
