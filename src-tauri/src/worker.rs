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
    loop {
        let svc = service.clone();
        let result = tokio::task::spawn_blocking(move || svc.poll_source(false)).await;
        match &result {
            Ok(Ok(true)) => {
                emit_changed(&app);
                // 有新待办或追问重入队时立即唤醒检测循环，不必干等 900ms 轮询间隔
                wakes.wake_detect();
            }
            Ok(Ok(false)) => {
                if first {
                    emit_changed(&app);
                }
            }
            Ok(Err(err)) => {
                eprintln!("[dingtalkmate] 采集失败：{err}");
                emit_changed(&app);
            }
            Err(err) => eprintln!("[dingtalkmate] 采集任务异常：{err}"),
        }
        first = false;

        let interval = service.current_settings().poll_interval_secs.clamp(3, 120);
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(interval)) => {},
            _ = wakes.ingest.notified() => {},
        }
    }
}

async fn detect_loop(app: AppHandle, service: Arc<Service>, wakes: WorkerWakes) {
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
                Ok(Ok(true)) => emit_changed(&app),
                Ok(Ok(false)) => break,
                Ok(Err(err)) => {
                    eprintln!("[dingtalkmate] 检测失败：{err}");
                    emit_changed(&app);
                    break;
                }
                Err(err) => {
                    eprintln!("[dingtalkmate] 检测任务异常：{err}");
                    break;
                }
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(900)) => {},
            _ = wakes.detect.notified() => {},
        }
    }
}
