//! 后台 worker：采集循环（轮询钉钉本地 SQLite 快照）与检测循环（消费 pending 待办并调用内置只读 AI 引擎）。

use std::{sync::Arc, time::Duration};

use dingtalk_mate_core::Service;
use tauri::{AppHandle, Emitter};
use tokio::sync::Notify;

pub const CHANGED_EVENT: &str = "dingtalkmate://changed";

/// 分离采集循环与检测循环的唤醒信号，避免 `notify_one()` 错唤醒另一条协程导致分析延迟或丢通知。
#[derive(Clone, Default)]
pub struct WorkerWakes {
    ingest: Arc<Notify>,
    detect: Arc<Notify>,
}

impl WorkerWakes {
    pub fn new() -> Self {
        Self {
            ingest: Arc::new(Notify::new()),
            detect: Arc::new(Notify::new()),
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

async fn ingest_loop(app: AppHandle, service: Arc<Service>, wakes: WorkerWakes) {
    let mut first = true;
    let mut last_error: Option<String> = None;
    loop {
        let svc = service.clone();
        // 把 poll 与 settings 读取放在同一 blocking 线程内，避免在 Tokio 异步协程中直接持 std::sync::Mutex + 读 SQLite
        let result = tokio::task::spawn_blocking(move || {
            let poll = svc.poll_source(false);
            let interval = svc.current_settings().poll_interval_secs.clamp(3, 120);
            (poll, interval)
        })
        .await;
        let interval = match &result {
            Ok((Ok(true), secs)) => {
                last_error = None;
                emit_changed(&app);
                // 有新待办或追问重入队时立即唤醒检测循环，不必干等 900ms 轮询间隔
                wakes.wake_detect();
                *secs
            }
            Ok((Ok(false), secs)) => {
                if first || last_error.is_some() {
                    last_error = None;
                    emit_changed(&app);
                }
                *secs
            }
            Ok((Err(err), secs)) => {
                let msg = err.to_string();
                eprintln!("[dingtalkmate] 采集失败：{msg}");
                // 持续相同报错只推送首次变化，避免每 5 秒触发一次全量 app.bootstrap 风暴
                if last_error.as_deref() != Some(msg.as_str()) {
                    last_error = Some(msg);
                    emit_changed(&app);
                }
                *secs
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
        }
    }
}

async fn detect_loop(app: AppHandle, service: Arc<Service>, wakes: WorkerWakes) {
    let mut last_error: Option<String> = None;
    let mut consecutive_errors: u32 = 0;
    loop {
        // 连续消费所有 pending，直到队列为空
        loop {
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
                    break;
                }
            }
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
        }
    }
}
