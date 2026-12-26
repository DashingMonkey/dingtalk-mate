//! 可注入时钟抽象：生产环境使用系统墙钟，单测与未来聊天模拟器可注入虚拟时钟以瞬移时间窗。

use std::sync::atomic::{AtomicI64, Ordering};

use crate::model::now_ms;

pub trait Clock: Send + Sync {
    /// 返回当前 Unix 毫秒时间戳。
    fn now_ms(&self) -> i64;
}

/// 生产默认时钟：读取操作系统实时时间。
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        now_ms()
    }
}

/// 虚拟时钟：供单元测试与未来聊天模拟器显式推进时间（避免 sleep 等待静默合批与冷却窗口）。
#[derive(Debug)]
pub struct VirtualClock {
    current_ms: AtomicI64,
}

impl VirtualClock {
    pub fn new(initial_ms: i64) -> Self {
        Self {
            current_ms: AtomicI64::new(initial_ms),
        }
    }

    pub fn set_ms(&self, ms: i64) {
        self.current_ms.store(ms, Ordering::SeqCst);
    }

    pub fn advance_ms(&self, delta_ms: i64) -> i64 {
        let mut next_val = 0i64;
        let _ = self
            .current_ms
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |cur| {
                let next = cur.saturating_add(delta_ms);
                next_val = next;
                Some(next)
            });
        next_val
    }

    pub fn advance_secs(&self, secs: i64) -> i64 {
        self.advance_ms(secs.saturating_mul(1_000))
    }

    pub fn advance_mins(&self, mins: i64) -> i64 {
        self.advance_ms(mins.saturating_mul(60_000))
    }
}

impl Clock for VirtualClock {
    fn now_ms(&self) -> i64 {
        self.current_ms.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_clock_advances_deterministically() {
        let clock = VirtualClock::new(1_700_000_000_000);
        assert_eq!(clock.now_ms(), 1_700_000_000_000);
        assert_eq!(clock.advance_secs(11), 1_700_000_011_000);
        assert_eq!(clock.advance_mins(15), 1_700_000_911_000);
        clock.set_ms(42);
        assert_eq!(clock.now_ms(), 42);
    }
}
