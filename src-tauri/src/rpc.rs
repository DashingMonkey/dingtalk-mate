//! 白名单 RPC 路由：前端只通过 `dingtalkmate_rpc(method, params)` 访问后端用例。

use std::sync::Arc;

use dingtalk_mate_core::{
    Service,
    model::{
        AuditExportInput, AuditTodoExportInput, BindingInput, ModelProbeInput, ModelSaveInput,
        ProjectInput, Settings,
    },
    updates,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tauri::{AppHandle, Manager};
use tokio::sync::Notify;
use url::Url;

use crate::{AppState, worker};

const ALLOWED_METHODS: &[&str] = &[
    "app.bootstrap",
    "app.copy",
    "app.pickDirectory",
    "app.openPath",
    "app.openExternal",
    "app.checkUpdates",
    "app.quit",
    "window.minimize",
    "window.toggleMaximize",
    "window.close",
    "window.show",
    "window.state",
    "window.setAppearance",
    "todo.complete",
    "todo.void",
    "todo.stop",
    "todo.setProjects",
    "todo.recheck",
    "todo.reopen",
    "todo.restore",
    "todo.ignore",
    "todo.delete",
    "todo.saveDraft",
    "todo.markCopied",
    "todo.bindingCandidates",
    "todo.rememberProjects",
    "project.save",
    "project.delete",
    "binding.save",
    "binding.delete",
    "binding.toggle",
    "settings.save",
    "source.refresh",
    "source.resetCursor",
    "model.save",
    "model.probe",
    "model.fetchModels",
    "audit.stats",
    "audit.clear",
    "audit.listConversations",
    "audit.exportMarkdown",
    "audit.exportTodo",
];

#[tauri::command]
pub async fn dingtalkmate_rpc(
    app: AppHandle,
    method: String,
    params: Option<Value>,
) -> Result<Value, String> {
    let state = app.state::<AppState>();
    let service = state.service.clone();
    let wake = state.wake.clone();
    let params = params.unwrap_or(Value::Null);
    tokio::task::spawn_blocking(move || dispatch(&app, &service, &wake, &method, params))
        .await
        .map_err(|e| format!("内部任务失败：{e}"))?
}

fn to_value<T: Serialize>(value: T) -> Result<Value, String> {
    serde_json::to_value(value).map_err(|e| e.to_string())
}

fn field<T: DeserializeOwned>(params: &Value, key: &str) -> Result<T, String> {
    let value = params
        .get(key)
        .cloned()
        .ok_or_else(|| format!("缺少参数 {key}"))?;
    serde_json::from_value(value).map_err(|e| format!("参数 {key} 格式错误：{e}"))
}

fn opt_field<T: DeserializeOwned>(params: &Value, key: &str) -> Result<Option<T>, String> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => serde_json::from_value(value.clone())
            .map(Some)
            .map_err(|e| format!("参数 {key} 格式错误：{e}")),
    }
}

fn ok() -> Result<Value, String> {
    Ok(json!({ "ok": true }))
}

fn main_window(app: &AppHandle) -> Result<tauri::WebviewWindow, String> {
    app.get_webview_window("main")
        .ok_or_else(|| "主窗口不存在".to_string())
}

#[cfg(target_os = "windows")]
fn normalize_windows_explorer_path(path: &std::path::Path) -> std::path::PathBuf {
    let raw = path.to_string_lossy();
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        return std::path::PathBuf::from(format!(r"\\{unc}"));
    }
    if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        return std::path::PathBuf::from(stripped);
    }
    path.to_path_buf()
}

fn open_path(path: &str) -> Result<(), String> {
    let p = std::path::Path::new(path);
    if !p.exists() {
        return Err(format!("路径不存在：{path}"));
    }
    if !p.is_dir() {
        return Err(format!("只允许打开文件夹目录：{path}"));
    }
    let canon = p.canonicalize().map_err(|e| format!("路径无效：{e}"))?;
    if !canon.is_dir() {
        return Err(format!("只允许打开文件夹目录：{path}"));
    }
    #[cfg(target_os = "windows")]
    let spawned = {
        let target = normalize_windows_explorer_path(&canon);
        std::process::Command::new("explorer").arg(&target).spawn()
    };
    #[cfg(target_os = "macos")]
    let spawned = std::process::Command::new("open").arg(&canon).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let spawned = std::process::Command::new("xdg-open").arg(&canon).spawn();
    spawned.map_err(|e| format!("无法打开：{e}"))?;
    Ok(())
}

fn open_external_url(raw: &str) -> Result<(), String> {
    let parsed = Url::parse(raw).map_err(|_| "外部链接格式无效".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err("只允许打开 http/https 外部链接".to_string());
    }
    let href = parsed.as_str();
    #[cfg(target_os = "windows")]
    let spawned = std::process::Command::new("explorer").arg(href).spawn();
    #[cfg(target_os = "macos")]
    let spawned = std::process::Command::new("open").arg(href).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let spawned = std::process::Command::new("xdg-open").arg(href).spawn();
    spawned.map_err(|e| format!("无法打开外部链接：{e}"))?;
    Ok(())
}

fn dispatch(
    app: &AppHandle,
    service: &Arc<Service>,
    wake: &Arc<Notify>,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    if !ALLOWED_METHODS.contains(&method) {
        return Err(format!("未知的方法：{method}"));
    }
    let err = |e: dingtalk_mate_core::CoreError| e.to_string();

    match method {
        "app.bootstrap" => to_value(service.bootstrap().map_err(err)?),
        "app.copy" => {
            let text: String = field(&params, "text")?;
            let mut clipboard =
                arboard::Clipboard::new().map_err(|e| format!("打开剪贴板失败：{e}"))?;
            clipboard
                .set_text(text)
                .map_err(|e| format!("写入剪贴板失败：{e}"))?;
            ok()
        }
        "app.pickDirectory" => {
            let initial: Option<String> = opt_field(&params, "initial")?;
            let mut dialog = rfd::FileDialog::new();
            if let Some(dir) = initial
                && !dir.trim().is_empty()
            {
                dialog = dialog.set_directory(dir);
            }
            let picked = dialog.pick_folder();
            Ok(json!({ "path": picked.map(|p| p.to_string_lossy().to_string()) }))
        }
        "app.openPath" => {
            let path: String = field(&params, "path")?;
            open_path(&path)?;
            ok()
        }
        "app.openExternal" => {
            let url: String = field(&params, "url")?;
            open_external_url(&url)?;
            ok()
        }
        "app.checkUpdates" => {
            let feed = updates::release_feed();
            updates::check_updates(
                feed.as_deref(),
                env!("CARGO_PKG_VERSION"),
                crate::node_platform(),
                crate::node_arch(),
            )
            .map_err(err)
        }
        "app.quit" => {
            app.exit(0);
            ok()
        }

        "window.minimize" => {
            main_window(app)?
                .minimize()
                .map_err(|e| format!("窗口操作失败：{e}"))?;
            ok()
        }
        "window.toggleMaximize" => {
            let window = main_window(app)?;
            let maximized = window
                .is_maximized()
                .map_err(|e| format!("窗口操作失败：{e}"))?;
            if maximized {
                window
                    .unmaximize()
                    .map_err(|e| format!("窗口操作失败：{e}"))?;
            } else {
                window
                    .maximize()
                    .map_err(|e| format!("窗口操作失败：{e}"))?;
            }
            ok()
        }
        "window.close" => {
            let window = main_window(app)?;
            if service.minimize_to_tray() {
                window.hide().map_err(|e| format!("隐藏到托盘失败：{e}"))?;
            } else {
                window.close().map_err(|e| format!("窗口操作失败：{e}"))?;
            }
            ok()
        }
        "window.show" => {
            let window = main_window(app)?;
            let _ = window.show();
            let _ = window.unminimize();
            let _ = window.set_focus();
            ok()
        }
        "window.state" => {
            let window = main_window(app)?;
            let maximized = window.is_maximized().unwrap_or(false);
            let full_screen = window.is_fullscreen().unwrap_or(false);
            Ok(json!({
                "platform": crate::node_platform(),
                "maximized": maximized,
                "fullScreen": full_screen,
            }))
        }
        "window.setAppearance" => {
            let theme: String =
                opt_field(&params, "theme")?.unwrap_or_else(|| "system".to_string());
            let dark: bool = field(&params, "dark")?;
            let window = main_window(app)?;
            crate::sync_native_window_appearance(&window, &theme, dark);
            ok()
        }

        "todo.complete" => {
            let id: String = field(&params, "id")?;
            let reply: Option<String> = opt_field(&params, "reply")?;
            to_value(service.complete_todo(&id, reply).map_err(err)?)
        }
        "todo.void" => {
            let id: String = field(&params, "id")?;
            to_value(service.void_todo(&id).map_err(err)?)
        }
        "todo.stop" => {
            let id: String = field(&params, "id")?;
            let todo = service.stop_todo(&id).map_err(err)?;
            wake.notify_one();
            to_value(todo)
        }
        "todo.setProjects" => {
            let id: String = field(&params, "id")?;
            let project_ids: Vec<String> = field(&params, "projectIds")?;
            let todo = service.set_todo_projects(&id, &project_ids).map_err(err)?;
            wake.notify_one();
            to_value(todo)
        }
        "todo.recheck" | "todo.reopen" => {
            let id: String = field(&params, "id")?;
            let todo = service.recheck_todo(&id).map_err(err)?;
            wake.notify_one();
            to_value(todo)
        }
        "todo.restore" => {
            let id: String = field(&params, "id")?;
            let todo = service.restore_todo(&id).map_err(err)?;
            wake.notify_one();
            to_value(todo)
        }
        "todo.ignore" => {
            let id: String = field(&params, "id")?;
            to_value(service.ignore_todo(&id).map_err(err)?)
        }
        "todo.delete" => {
            let id: String = field(&params, "id")?;
            service.delete_todo(&id).map_err(err)?;
            ok()
        }
        "todo.saveDraft" => {
            let id: String = field(&params, "id")?;
            let reply: String = field(&params, "reply")?;
            to_value(service.save_draft(&id, &reply).map_err(err)?)
        }
        "todo.markCopied" => {
            let id: String = field(&params, "id")?;
            to_value(service.mark_copied(&id).map_err(err)?)
        }
        "todo.bindingCandidates" => {
            let id: String = field(&params, "id")?;
            to_value(service.todo_binding_candidates(&id).map_err(err)?)
        }
        "todo.rememberProjects" => {
            let id: String = field(&params, "id")?;
            let project_ids: Vec<String> = field(&params, "projectIds")?;
            let binding = service
                .remember_todo_projects(&id, &project_ids)
                .map_err(err)?;
            worker::emit_changed(app);
            to_value(binding)
        }

        "project.save" => {
            let input: ProjectInput =
                serde_json::from_value(params).map_err(|e| format!("项目参数错误：{e}"))?;
            let saved = service.save_project(input).map_err(err)?;
            wake.notify_one();
            to_value(saved)
        }
        "project.delete" => {
            let id: String = field(&params, "id")?;
            service.delete_project(&id).map_err(err)?;
            wake.notify_one();
            ok()
        }

        "binding.save" => {
            let input: BindingInput =
                serde_json::from_value(params).map_err(|e| format!("关联参数错误：{e}"))?;
            to_value(service.save_binding(input).map_err(err)?)
        }
        "binding.delete" => {
            let id: String = field(&params, "id")?;
            service.delete_binding(&id).map_err(err)?;
            ok()
        }
        "binding.toggle" => {
            let id: String = field(&params, "id")?;
            let enabled: bool = field(&params, "enabled")?;
            to_value(service.toggle_binding(&id, enabled).map_err(err)?)
        }

        "settings.save" => {
            let settings: Settings =
                serde_json::from_value(params).map_err(|e| format!("设置参数错误：{e}"))?;
            let saved = service.save_settings(settings).map_err(err)?;
            wake.notify_one();
            to_value(saved)
        }
        "source.refresh" => {
            service.poll_source(true).map_err(err)?;
            wake.notify_one();
            worker::emit_changed(app);
            to_value(service.source_status())
        }
        "source.resetCursor" => to_value(service.reset_cursor().map_err(err)?),
        "model.save" => {
            let input: ModelSaveInput =
                serde_json::from_value(params).map_err(|e| format!("模型配置参数错误：{e}"))?;
            let saved = service.save_model_settings(input).map_err(err)?;
            wake.notify_one();
            to_value(saved)
        }
        "model.probe" => {
            let input: ModelProbeInput = if params.is_null() {
                ModelProbeInput::default()
            } else {
                serde_json::from_value(params).map_err(|e| format!("模型探测参数错误：{e}"))?
            };
            to_value(service.probe_model(input))
        }
        "model.fetchModels" => {
            let input: ModelProbeInput = if params.is_null() {
                ModelProbeInput::default()
            } else {
                serde_json::from_value(params).map_err(|e| format!("模型探测参数错误：{e}"))?
            };
            to_value(service.fetch_remote_models(input).map_err(err)?)
        }
        "audit.stats" => to_value(service.audit_stats().map_err(err)?),
        "audit.clear" => {
            service.clear_audit_logs().map_err(err)?;
            ok()
        }
        "audit.listConversations" => {
            if !service.current_settings().audit_enabled {
                return Err("请先在设置的高级选项中开启「诊断审计」".into());
            }
            let days: u32 = opt_field(&params, "days")?.unwrap_or(30);
            let include_bots: bool = opt_field(&params, "includeBots")?.unwrap_or(false);
            to_value(
                service
                    .list_audit_conversations(days, include_bots)
                    .map_err(err)?,
            )
        }
        "audit.exportMarkdown" => {
            if !service.current_settings().audit_enabled {
                return Err("请先在设置的高级选项中开启「诊断审计」".into());
            }
            let mode: String = opt_field(&params, "mode")?.unwrap_or_else(|| "save".into());
            let input: AuditExportInput =
                serde_json::from_value(params).map_err(|e| format!("导出参数错误：{e}"))?;
            let res = service.export_audit_markdown(&input).map_err(err)?;
            finalize_audit_export(res, &mode)
        }
        "audit.exportTodo" => {
            if !service.current_settings().audit_enabled {
                return Err("请先在设置的高级选项中开启「诊断审计」".into());
            }
            let mode: String = opt_field(&params, "mode")?.unwrap_or_else(|| "save".into());
            let input: AuditTodoExportInput =
                serde_json::from_value(params).map_err(|e| format!("任务导出参数错误：{e}"))?;
            let res = service.export_todo_audit_markdown(&input).map_err(err)?;
            finalize_audit_export(res, &mode)
        }
        _ => Err(format!("未知的方法：{method}")),
    }
}

fn finalize_audit_export(
    mut res: dingtalk_mate_core::AuditExportResult,
    mode: &str,
) -> Result<Value, String> {
    if mode == "copy" {
        let mut clipboard =
            arboard::Clipboard::new().map_err(|e| format!("打开剪贴板失败：{e}"))?;
        clipboard
            .set_text(res.markdown)
            .map_err(|e| format!("写入剪贴板失败：{e}"))?;
        res.markdown = String::new();
        return to_value(res);
    }

    let picked = rfd::FileDialog::new()
        .set_file_name(&res.suggested_filename)
        .add_filter("Markdown", &["md"])
        .save_file();
    let Some(path) = picked else {
        res.markdown = String::new();
        res.cancelled = true;
        return to_value(res);
    };
    std::fs::write(&path, res.markdown.as_bytes()).map_err(|e| format!("保存导出文件失败：{e}"))?;
    res.saved_path = Some(path.to_string_lossy().to_string());
    res.saved_dir = path.parent().map(|p| p.to_string_lossy().to_string());
    res.markdown = String::new();
    to_value(res)
}
