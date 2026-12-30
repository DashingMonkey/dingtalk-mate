//! 后台 worker：采集循环（轮询钉钉本地 SQLite 快照）与检测循环（消费 pending 待办并调用内置只读 AI 引擎）。

use std::{sync::Arc, time::Duration};

use dingtalk_mate_core::Service;
use tauri::{AppHandle, Emitter};
use tokio::sync::{Notify, watch};

pub const CHANGED_EVENT: &str = "dingtalkmate://changed";

/// 分离采集循环与检测循环的唤醒信号与停机广播，避免 `notify_one()` 错唤醒并支持退出时优雅停机。
#[derive(Clone)]
pub struct WorkerWakes {
    ingest: Arc<Notify>,
    detect: Arc<Notify>,
    shutdown_tx: watch::Sender<bool>,
}

impl Default for WorkerWakes {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkerWakes {
    pub fn new() -> Self {
        let (shutdown_tx, _) = watch::channel(false);
        Self {
            ingest: Arc::new(Notify::new()),
            detect: Arc::new(Notify::new()),
            shutdown_tx,
        }
    }

    pub fn wake_ingest(&self) {
        self.ingest.notify_one();
    }

    pub fn wake_detect(&self) {
        self.detect.notify_one();
    }

    pub fn wake_all(&self) {
        self.wake_ingest();
        self.wake_detect();
    }

    pub fn signal_shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
        self.wake_all();
    }

    pub fn subscribe_shutdown(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    pub fn is_shutting_down(&self) -> bool {
        *self.shutdown_tx.borrow()
    }
}

pub fn emit_changed(app: &AppHandle) {
    let _ = app.emit(CHANGED_EVENT, ());
}

pub fn spawn(app: AppHandle, service: Arc<Service>, wakes: WorkerWakes) {
    let ingest_app = app.clone();
    let ingest_service = service.clone();
    let ingest_wakes = wakes.clone();
    tauri::async_runtime::spawn(async move {
        ingest_loop(ingest_app, ingest_service, ingest_wakes).await;
    });

    tauri::async_runtime::spawn(async move {
        detect_loop(app, service, wakes).await;
    });
}

#[derive(PartialEq, Eq)]
struct SourceStatusSig {
    configured: bool,
    ok: bool,
    paused: bool,
    conversation_count: i64,
    pause_reason: Option<String>,
    error: Option<String>,
}

async fn ingest_loop(app: AppHandle, service: Arc<Service>, wakes: WorkerWakes) {
    let mut first = true;
    let mut last_error: Option<String> = None;
    let mut last_status_sig: Option<SourceStatusSig> = None;
    let mut shutdown_rx = wakes.subscribe_shutdown();
    loop {
        if wakes.is_shutting_down() || service.is_shutting_down() {
            break;
        }
        let svc = service.clone();
        // 把 poll 与 settings 读取放在同一 blocking 线程内，避免在 Tokio 异步协程中直接持 std::sync::Mutex + 读 SQLite
        let result = tokio::task::spawn_blocking(move || {
            let poll = svc.poll_source(false);
            let status = svc.source_status();
            let sig = SourceStatusSig {
                configured: status.configured,
                ok: status.ok,
                paused: status.paused,
                conversation_count: status.conversation_count,
                pause_reason: status.pause_reason,
                error: status.error,
            };
            let interval = svc.current_settings().poll_interval_secs.clamp(3, 120);
            (poll, sig, interval)
        })
        .await;
        if wakes.is_shutting_down() || service.is_shutting_down() {
            break;
        }
        let interval = match result {
            Ok((Ok(true), sig, secs)) => {
                last_error = None;
                last_status_sig = Some(sig);
                emit_changed(&app);
                // 有新待办或追问重入队时立即唤醒检测循环，不必干等 900ms 轮询间隔
                wakes.wake_detect();
                secs
            }
            Ok((Ok(false), sig, secs)) => {
                let status_changed = last_status_sig.as_ref() != Some(&sig);
                last_status_sig = Some(sig);
                if first || last_error.is_some() || status_changed {
                    last_error = None;
                    emit_changed(&app);
                }
                secs
            }
            Ok((Err(err), sig, secs)) => {
                let msg = err.to_string();
                eprintln!("[dingtalkmate] 采集失败：{msg}");
                let status_changed = last_status_sig.as_ref() != Some(&sig);
                last_status_sig = Some(sig);
                // 持续相同报错且状态未变时只推送首次变化，避免每 5 秒触发一次全量 app.bootstrap 风暴
                if last_error.as_deref() != Some(msg.as_str()) || status_changed {
                    last_error = Some(msg);
                    emit_changed(&app);
                }
                secs
            }
            Err(err) => {
                eprintln!("[dingtalkmate] 采集任务异常：{err}");
                5
            }
        };
        first = false;

        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(interval)) => {},
            _ = wakes.ingest.notified() => {},
            res = shutdown_rx.changed() => {
                if res.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }
}

async fn detect_loop(app: AppHandle, service: Arc<Service>, wakes: WorkerWakes) {
    let mut last_error: Option<String> = None;
    let mut consecutive_errors: u32 = 0;
    let mut shutdown_rx = wakes.subscribe_shutdown();
    loop {
        if wakes.is_shutting_down() || service.is_shutting_down() {
            break;
        }
        // 连续消费所有 pending，直到队列为空
        loop {
            if wakes.is_shutting_down() || service.is_shutting_down() {
                break;
            }
            let svc = service.clone();
            let started_app = app.clone();
            match tokio::task::spawn_blocking(move || {
                svc.run_one_detection_with_hook(move || emit_changed(&started_app))
            })
            .await
            {
                Ok(Ok(true)) => {
                    last_error = None;
                    consecutive_errors = 0;
                    emit_changed(&app);
                }
                Ok(Ok(false)) => {
                    last_error = None;
                    consecutive_errors = 0;
                    break;
                }
                Ok(Err(err)) => {
                    let msg = err.to_string();
                    eprintln!("[dingtalkmate] 检测失败：{msg}");
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    if last_error.as_deref() != Some(msg.as_str()) {
                        last_error = Some(msg);
                        emit_changed(&app);
                    }
                    break;
                }
                Err(err) => {
                    eprintln!("[dingtalkmate] 检测任务异常：{err}");
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    // ActiveDetectionGuard 已将库中状态回落为 failed，通知前端刷新避免卡片永久卡在「分析中」
                    emit_changed(&app);
                    break;
                }
            }
        }
        if wakes.is_shutting_down() || service.is_shutting_down() {
            break;
        }
        let sleep_ms = if consecutive_errors == 0 {
            900
        } else {
            (900u64 * (1u64 << consecutive_errors.min(4))).min(15_000)
        };
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(sleep_ms)) => {},
            _ = wakes.detect.notified() => {
                consecutive_errors = 0;
            },
            res = shutdown_rx.changed() => {
                if res.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }
}
