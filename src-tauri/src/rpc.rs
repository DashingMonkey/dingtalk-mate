//! 白名单 RPC 路由：前端只通过 `dingtalkmate_rpc(method, params)` 访问后端用例。

use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, atomic::Ordering},
};

use dingtalk_mate_core::{
    Service,
    model::{
        AuditExportInput, AuditTodoExportInput, BindingInput, ModelAllocationInput,
        ModelProbeInput, ModelProviderSaveInput, ModelSaveInput, ProjectInput, Settings,
    },
    service::reject_unc_or_device_path,
    updates,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tauri::{AppHandle, Manager};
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
    "todo.saveMarkdown",
    "todo.markCopied",
    "todo.readImage",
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
    "model.saveProvider",
    "model.deleteProvider",
    "model.saveAllocation",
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
    if !ALLOWED_METHODS.contains(&method.as_str()) {
        return Err(format!("未知的方法：{method}"));
    }
    let params = params.unwrap_or(Value::Null);

    // 原生文件/目录弹窗改用异步 AsyncFileDialog 并绑定父窗口，
    // 避免在 spawn_blocking 中阻塞 macOS 主线程或引发 Windows 非模态 / COM 冲突。
    match method.as_str() {
        "app.pickDirectory" => return handle_pick_directory(&app, &params).await,
        "todo.saveMarkdown" => return handle_todo_save_markdown(&app, &params).await,
        "audit.exportMarkdown" => return handle_audit_export(&app, params, false).await,
        "audit.exportTodo" => return handle_audit_export(&app, params, true).await,
        _ => {}
    }

    let state = app.state::<AppState>();
    let service = state.service.clone();
    let wakes = state.wakes.clone();
    tokio::task::spawn_blocking(move || dispatch(&app, &service, &wakes, &method, params))
        .await
        .map_err(|e| format!("内部任务失败：{e}"))?
}

async fn handle_pick_directory(app: &AppHandle, params: &Value) -> Result<Value, String> {
    let initial: Option<String> = opt_field(params, "initial")?;
    let mut dialog = rfd::AsyncFileDialog::new();
    if let Some(win) = app.get_webview_window("main") {
        dialog = dialog.set_parent(&win);
    }
    if let Some(dir) = initial.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
        // 先拒绝 UNC / 设备路径，再放到阻塞池检查 is_dir()，避免在 Tokio 异步工作线程做阻塞 I/O 或外连 SMB
        if reject_unc_or_device_path(&dir).is_ok() {
            let dir_check = dir.clone();
            let is_dir = tokio::task::spawn_blocking(move || Path::new(&dir_check).is_dir())
                .await
                .unwrap_or(false);
            if is_dir {
                dialog = dialog.set_directory(Path::new(&dir));
            }
        }
    }
    let picked = dialog.pick_folder().await;
    if let Some(handle) = picked {
        let chosen = handle.path().to_string_lossy().to_string();
        reject_unc_or_device_path(&chosen).map_err(|e| e.to_string())?;
        return Ok(json!({ "path": Some(chosen) }));
    }
    Ok(json!({ "path": Option::<String>::None }))
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    // 拒绝覆盖符号链接目标，防止通过预置 symlink 越权覆写敏感文件
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err("安全限制：拒绝写入符号链接文件".into());
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| "导出目标路径无效".to_string())?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("export.md");
    let pid = std::process::id();
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_path = parent.join(format!(".{file_name}.tmp.{pid}.{nonce}"));

    let write_res: Result<(), String> = (|| {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&tmp_path)
            .map_err(|e| format!("创建临时导出文件失败：{e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .map_err(|e| format!("设置导出文件权限失败：{e}"))?;
            let actual_mode = file
                .metadata()
                .map_err(|e| format!("读取导出文件权限失败：{e}"))?
                .permissions()
                .mode()
                & 0o777;
            if actual_mode != 0o600 {
                return Err(format!("导出文件权限不符合安全要求（0o{actual_mode:o}）"));
            }
        }
        file.write_all(bytes)
            .map_err(|e| format!("保存导出文件失败：{e}"))?;
        file.sync_all()
            .map_err(|e| format!("刷盘导出文件失败：{e}"))?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("提交导出文件失败：{err}"));
    }
    Ok(())
}

async fn handle_audit_export(
    app: &AppHandle,
    params: Value,
    single_todo: bool,
) -> Result<Value, String> {
    let mode: String = opt_field(&params, "mode")?.unwrap_or_else(|| "save".into());
    let state = app.state::<AppState>();
    let service = state.service.clone();

    let mut res = tokio::task::spawn_blocking(move || -> Result<_, String> {
        if !service.current_settings().audit_enabled {
            return Err("请先在设置的高级选项中开启「诊断审计」".into());
        }
        let err = |e: dingtalk_mate_core::CoreError| e.to_string();
        if single_todo {
            let input: AuditTodoExportInput =
                serde_json::from_value(params).map_err(|e| format!("任务导出参数错误：{e}"))?;
            service.export_todo_audit_markdown(&input).map_err(err)
        } else {
            let input: AuditExportInput =
                serde_json::from_value(params).map_err(|e| format!("导出参数错误：{e}"))?;
            service.export_audit_markdown(&input).map_err(err)
        }
    })
    .await
    .map_err(|e| format!("内部任务失败：{e}"))??;

    if mode == "copy" {
        let app_clone = app.clone();
        let md = std::mem::take(&mut res.markdown);
        tokio::task::spawn_blocking(move || app_clone.state::<AppState>().set_clipboard_text(md))
            .await
            .map_err(|e| format!("内部任务失败：{e}"))??;
        return to_value(res);
    }

    let _guard = SaveMarkdownGuard::try_acquire(&state)?;

    let mut dialog = rfd::AsyncFileDialog::new()
        .set_file_name(&res.suggested_filename)
        .add_filter("Markdown", &["md"]);
    if let Some(win) = app.get_webview_window("main") {
        dialog = dialog.set_parent(&win);
    }
    let Some(handle) = dialog.save_file().await else {
        res.markdown = String::new();
        res.cancelled = true;
        return to_value(res);
    };
    let path: PathBuf = handle.path().to_path_buf();
    let path_str = path.to_string_lossy().to_string();
    reject_unc_or_device_path(&path_str).map_err(|e| e.to_string())?;
    let md_bytes = std::mem::take(&mut res.markdown).into_bytes();
    let app_for_write = app.clone();
    let path_for_write = path.clone();
    // 写盘与 record_export_dir（canonicalize + Mutex）均在阻塞池完成，不阻塞 Tokio 异步工作线程
    let saved_dir = tokio::task::spawn_blocking(move || {
        write_and_record_export_file(&app_for_write, &path_for_write, &md_bytes)
    })
    .await
    .map_err(|e| format!("内部任务失败：{e}"))??;

    res.saved_dir = saved_dir;
    res.saved_path = Some(path_str);
    to_value(res)
}

fn write_and_record_export_file(
    app: &AppHandle,
    path: &Path,
    bytes: &[u8],
) -> Result<Option<String>, String> {
    write_private_file(path, bytes)?;
    let Some(parent) = path.parent() else {
        return Ok(None);
    };
    let recorded = app
        .state::<AppState>()
        .record_export_dir(parent.to_path_buf());
    let chosen = recorded.unwrap_or_else(|| parent.to_path_buf());
    #[cfg(target_os = "windows")]
    let Ok(chosen) = normalize_windows_local_path(&chosen) else {
        return Ok(None);
    };
    Ok(Some(chosen.to_string_lossy().to_string()))
}

struct SaveMarkdownGuard<'a>(&'a AppState);
impl<'a> SaveMarkdownGuard<'a> {
    fn try_acquire(state: &'a AppState) -> Result<Self, String> {
        if state
            .saving_markdown
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err("已有导出保存任务正在进行，请稍候".into());
        }
        Ok(Self(state))
    }
}
impl Drop for SaveMarkdownGuard<'_> {
    fn drop(&mut self) {
        self.0.saving_markdown.store(false, Ordering::Release);
    }
}

const MAX_TASK_EXPORT_BYTES: usize = 16 * 1024 * 1024;

/// 净化前端传入的建议文件名：剥离任何路径分隔符与非法控制字符，拦截 Windows 保留设备名并限制 UTF-8 字节长度，确保仅保留安全的 `.md` 基础文件名。
fn sanitize_markdown_filename(raw: Option<&str>) -> String {
    const FALLBACK: &str = "dingtalkmate-tasks.md";
    // 为 `.md`（3 字节）与 `write_private_file` 的 `.{name}.tmp.{pid}.{nonce}`（~35 字节）预留充足余量，确保远低于 255 字节文件系统组件上限
    const MAX_STEM_BYTES: usize = 160;

    let candidate = raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| s.rsplit(['/', '\\']).next())
        .unwrap_or(FALLBACK);

    let cleaned: String = candidate
        .chars()
        .filter(|&c| {
            !c.is_control() && !matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        })
        .collect();
    let trimmed = cleaned.trim();
    let raw_stem = if trimmed.to_ascii_lowercase().ends_with(".md") {
        &trimmed[..trimmed.len() - 3]
    } else {
        trimmed
    };
    let mut stem = String::new();
    for ch in raw_stem
        .trim_matches(|c: char| c == '.' || c.is_whitespace())
        .chars()
    {
        if stem.len() + ch.len_utf8() > MAX_STEM_BYTES {
            break;
        }
        stem.push(ch);
    }
    let stem = stem.trim_matches(|c: char| c == '.' || c.is_whitespace());
    if stem.is_empty() {
        return FALLBACK.to_string();
    }
    // Windows 路径解析会按首个 `.` 之前的去空格主干匹配保留设备名（如 `CON.2026.md`、`nul .1.md`）
    let first_seg = stem
        .split('.')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase();
    let is_windows_reserved = matches!(
        first_seg.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "CONIN$"
            | "CONOUT$"
            | "COM0"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT0"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    );
    if is_windows_reserved {
        return FALLBACK.to_string();
    }
    format!("{stem}.md")
}

async fn handle_todo_save_markdown(app: &AppHandle, params: &Value) -> Result<Value, String> {
    let state = app.state::<AppState>();
    let _guard = SaveMarkdownGuard::try_acquire(&state)?;

    let markdown: String = field(params, "markdown")?;
    if markdown.trim().is_empty() {
        return Err("导出内容不能为空".into());
    }
    if markdown.len() > MAX_TASK_EXPORT_BYTES {
        return Err("导出内容体积超出上限（16 MB）".into());
    }
    let suggested: Option<String> = opt_field(params, "suggestedFilename")?;
    let file_name = sanitize_markdown_filename(suggested.as_deref());

    let mut dialog = rfd::AsyncFileDialog::new()
        .set_file_name(&file_name)
        .add_filter("Markdown", &["md"]);
    if let Some(win) = app.get_webview_window("main") {
        dialog = dialog.set_parent(&win);
    }
    let Some(handle) = dialog.save_file().await else {
        return Ok(json!({
            "savedPath": Value::Null,
            "savedDir": Value::Null,
            "cancelled": true,
        }));
    };

    let path: PathBuf = handle.path().to_path_buf();
    let path_str = path.to_string_lossy().to_string();
    reject_unc_or_device_path(&path_str).map_err(|e| e.to_string())?;

    let md_bytes = markdown.into_bytes();
    let app_for_write = app.clone();
    let path_for_write = path.clone();
    let saved_dir = tokio::task::spawn_blocking(move || {
        write_and_record_export_file(&app_for_write, &path_for_write, &md_bytes)
    })
    .await
    .map_err(|e| format!("内部任务失败：{e}"))??;

    Ok(json!({
        "savedPath": path_str,
        "savedDir": saved_dir,
        "cancelled": false,
    }))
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
#[link(name = "shell32")]
unsafe extern "system" {
    fn ShellExecuteW(
        hwnd: *mut core::ffi::c_void,
        lp_operation: *const u16,
        lp_file: *const u16,
        lp_parameters: *const u16,
        lp_directory: *const u16,
        n_show_cmd: i32,
    ) -> isize;
}

#[cfg(target_os = "windows")]
#[link(name = "ole32")]
unsafe extern "system" {
    fn CoInitializeEx(pv_reserved: *mut core::ffi::c_void, dw_co_init: u32) -> i32;
    fn CoUninitialize();
}

#[cfg(target_os = "windows")]
fn windows_shell_open(target: &str, is_dir: bool) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;

    struct ComStaGuard(bool);
    impl Drop for ComStaGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe {
                    CoUninitialize();
                }
            }
        }
    }

    const COINIT_APARTMENTTHREADED: u32 = 0x2;
    const COINIT_DISABLE_OLE1DDE: u32 = 0x4;
    let hr = unsafe {
        CoInitializeEx(
            std::ptr::null_mut(),
            COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE,
        )
    };
    // S_OK (0) 或 S_FALSE (1) 需要对称调用 CoUninitialize；RPC_E_CHANGED_MODE 等失败则不调用
    let _com = ComStaGuard(hr == 0 || hr == 1);

    let verb = if is_dir { "explore" } else { "open" };
    let op: Vec<u16> = std::ffi::OsStr::new(verb)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let file: Vec<u16> = std::ffi::OsStr::new(target)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let res = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            op.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            5, // SW_SHOW
        )
    };
    if res <= 32 {
        return Err(format!("系统打开失败（错误码 {res}）"));
    }
    Ok(())
}

#[cfg(any(target_os = "windows", test))]
fn normalize_windows_local_path(path: &Path) -> Result<PathBuf, String> {
    let raw = path.to_string_lossy();
    let upper = raw.to_ascii_uppercase();
    if upper.starts_with(r"\\?\UNC\")
        || upper.starts_with(r"\\.\")
        || upper.starts_with(r"\\?\GLOBALROOT")
        || upper.starts_with(r"\\?\VOLUME{")
        || (raw.starts_with(r"\\") && !raw.starts_with(r"\\?\"))
    {
        return Err("安全限制：不支持打开远程 UNC 网络共享或设备路径".to_string());
    }
    if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        reject_unc_or_device_path(stripped).map_err(|e| e.to_string())?;
        return Ok(PathBuf::from(stripped));
    }
    Ok(path.to_path_buf())
}

#[cfg(target_os = "macos")]
fn is_macos_bundle_dir(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "app"
            | "appex"
            | "appbundle"
            | "workflow"
            | "scptd"
            | "action"
            | "pkg"
            | "mpkg"
            | "bundle"
            | "framework"
            | "kext"
            | "plugin"
            | "prefpane"
            | "xpc"
            | "service"
            | "qlgenerator"
            | "saver"
            | "wdgt"
            | "mdimporter"
            | "command"
            | "tool"
            | "driver"
            | "dext"
            | "systemextension"
    )
}

#[cfg(unix)]
fn spawn_and_reap(mut cmd: std::process::Command, label: &str) -> Result<(), String> {
    let mut child = cmd.spawn().map_err(|e| format!("{label}：{e}"))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

fn normalize_path_for_compare(raw: &str) -> String {
    let mut s = raw.trim().replace('\\', "/");
    if let Some(rest) = s.strip_prefix("//?/") {
        s = rest.to_string();
    }
    while s.len() > 1 && s.ends_with('/') {
        s.pop();
    }
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    {
        s.to_ascii_lowercase()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        s
    }
}

/// 在不触碰目标路径文件系统的前提下，先与白名单（已登记项目目录 + 本次导出目录）完成词法匹配，
/// 杜绝预白名单 `exists()/is_dir()/canonicalize()` 触发 SMB 外连或泄露目录存在性预言机。
fn resolve_whitelisted_open_dir(
    app: &AppHandle,
    service: &Service,
    trimmed: &str,
) -> Option<PathBuf> {
    let req_norm = normalize_path_for_compare(trimmed);
    // `mut` 仅在 macOS 的 /private 前缀补全分支里会用到，其他平台会触发 unused_mut。
    #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
    let mut req_variants = vec![req_norm.clone()];
    #[cfg(target_os = "macos")]
    {
        if let Some(rest) = req_norm.strip_prefix("/private/") {
            req_variants.push(format!("/{rest}"));
        } else if req_norm.starts_with('/') {
            req_variants.push(format!("/private{req_norm}"));
        }
    }

    let matches_any = |candidate_str: &str| -> bool {
        let cand_norm = normalize_path_for_compare(candidate_str);
        req_variants.iter().any(|v| v == &cand_norm)
    };

    if let Ok(projects) = service.list_projects() {
        for proj in projects {
            if reject_unc_or_device_path(&proj.path).is_err() {
                continue;
            }
            let raw_hit = matches_any(&proj.path);
            let canon_opt = Path::new(&proj.path).canonicalize().ok();
            let canon_hit = canon_opt
                .as_ref()
                .is_some_and(|c| matches_any(&c.to_string_lossy()));
            if (raw_hit || canon_hit)
                && let Some(canon) = canon_opt
            {
                return Some(canon);
            }
        }
    }
    if let Some(state) = app.try_state::<AppState>() {
        let dirs = state
            .recent_export_dirs
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        for d in dirs.iter() {
            if matches_any(&d.to_string_lossy()) {
                return Some(d.clone());
            }
        }
    }
    None
}

fn open_path(app: &AppHandle, service: &Service, path: &str) -> Result<(), String> {
    const DENY_MSG: &str = "安全限制：仅允许打开已登记的项目目录或本次导出目录";
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("路径不能为空".to_string());
    }
    reject_unc_or_device_path(trimmed).map_err(|e| e.to_string())?;
    let expected_canon =
        resolve_whitelisted_open_dir(app, service, trimmed).ok_or_else(|| DENY_MSG.to_string())?;
    let canon = Path::new(trimmed)
        .canonicalize()
        .map_err(|_| DENY_MSG.to_string())?;
    // Windows 下 canonicalize() 会为本地盘符加上 `\\?\` 前缀，需由 normalize_windows_local_path 拒绝 UNC/设备路径并剥离合法盘符前缀
    #[cfg(target_os = "windows")]
    let win_target = normalize_windows_local_path(&canon)?;
    #[cfg(not(target_os = "windows"))]
    reject_unc_or_device_path(&canon.to_string_lossy()).map_err(|e| e.to_string())?;
    if canon != expected_canon || !canon.is_dir() {
        return Err(DENY_MSG.to_string());
    }
    #[cfg(target_os = "macos")]
    {
        if is_macos_bundle_dir(&canon) {
            return Err("安全限制：不允许打开可执行应用包目录".to_string());
        }
        let mut cmd = std::process::Command::new("/usr/bin/open");
        cmd.args(["-a", "Finder", "--"]).arg(&canon);
        spawn_and_reap(cmd, "无法打开目录")
    }
    #[cfg(target_os = "windows")]
    {
        windows_shell_open(&win_target.to_string_lossy(), true)
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let bin = if Path::new("/usr/bin/xdg-open").is_file() {
            "/usr/bin/xdg-open"
        } else {
            "xdg-open"
        };
        let mut cmd = std::process::Command::new(bin);
        cmd.arg(&canon);
        spawn_and_reap(cmd, "无法打开目录")
    }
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
    {
        windows_shell_open(href, false)
    }
    #[cfg(target_os = "macos")]
    {
        let mut cmd = std::process::Command::new("/usr/bin/open");
        cmd.arg(href);
        spawn_and_reap(cmd, "无法打开外部链接")
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let bin = if Path::new("/usr/bin/xdg-open").is_file() {
            "/usr/bin/xdg-open"
        } else {
            "xdg-open"
        };
        let mut cmd = std::process::Command::new(bin);
        cmd.arg(href);
        spawn_and_reap(cmd, "无法打开外部链接")
    }
}

fn dispatch(
    app: &AppHandle,
    service: &Arc<Service>,
    wakes: &worker::WorkerWakes,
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
            app.state::<AppState>().set_clipboard_text(text)?;
            ok()
        }
        "app.openPath" => {
            let path: String = field(&params, "path")?;
            open_path(app, service, &path)?;
            ok()
        }
        "app.openExternal" => {
            let url: String = field(&params, "url")?;
            open_external_url(&url)?;
            ok()
        }
        "app.checkUpdates" => {
            let feed = updates::release_feed();
            let current_version = app.package_info().version.to_string();
            updates::check_updates(
                feed.as_deref(),
                &current_version,
                crate::node_platform(),
                crate::node_arch(),
            )
            .map_err(err)
        }
        "app.quit" => {
            wakes.signal_shutdown();
            service.shutdown();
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
            let hide_to_tray = app
                .try_state::<AppState>()
                .map(|s| s.tray_available.load(Ordering::Relaxed) && service.minimize_to_tray())
                .unwrap_or(false);
            if hide_to_tray {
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
            wakes.wake_detect();
            to_value(todo)
        }
        "todo.setProjects" => {
            let id: String = field(&params, "id")?;
            let project_ids: Vec<String> = field(&params, "projectIds")?;
            let todo = service.set_todo_projects(&id, &project_ids).map_err(err)?;
            wakes.wake_detect();
            to_value(todo)
        }
        "todo.recheck" | "todo.reopen" => {
            let id: String = field(&params, "id")?;
            let todo = service.recheck_todo(&id).map_err(err)?;
            wakes.wake_detect();
            to_value(todo)
        }
        "todo.restore" => {
            let id: String = field(&params, "id")?;
            let todo = service.restore_todo(&id).map_err(err)?;
            wakes.wake_detect();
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
        "todo.readImage" => {
            let id: String = field(&params, "id")?;
            let path: String = field(&params, "path")?;
            to_value(service.read_todo_image(&id, &path).map_err(err)?)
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
            wakes.wake_all();
            to_value(saved)
        }
        "project.delete" => {
            let id: String = field(&params, "id")?;
            service.delete_project(&id).map_err(err)?;
            wakes.wake_all();
            ok()
        }

        "binding.save" => {
            let input: BindingInput =
                serde_json::from_value(params).map_err(|e| format!("关联参数错误：{e}"))?;
            let saved = service.save_binding(input).map_err(err)?;
            wakes.wake_ingest();
            to_value(saved)
        }
        "binding.delete" => {
            let id: String = field(&params, "id")?;
            service.delete_binding(&id).map_err(err)?;
            wakes.wake_ingest();
            ok()
        }
        "binding.toggle" => {
            let id: String = field(&params, "id")?;
            let enabled: bool = field(&params, "enabled")?;
            let saved = service.toggle_binding(&id, enabled).map_err(err)?;
            wakes.wake_ingest();
            to_value(saved)
        }

        "settings.save" => {
            let settings: Settings =
                serde_json::from_value(params).map_err(|e| format!("设置参数错误：{e}"))?;
            let saved = service.save_settings(settings).map_err(err)?;
            wakes.wake_all();
            worker::emit_changed(app);
            to_value(saved)
        }
        "source.refresh" => {
            let status = service.refresh_source_manual().map_err(err)?;
            wakes.wake_detect();
            worker::emit_changed(app);
            to_value(status)
        }
        "source.resetCursor" => to_value(service.reset_cursor().map_err(err)?),
        "model.save" => {
            let input: ModelSaveInput =
                serde_json::from_value(params).map_err(|e| format!("模型配置参数错误：{e}"))?;
            let saved = service.save_model_settings(input).map_err(err)?;
            wakes.wake_all();
            worker::emit_changed(app);
            to_value(saved)
        }
        "model.saveProvider" => {
            let input: ModelProviderSaveInput =
                serde_json::from_value(params).map_err(|e| format!("模型服务商参数错误：{e}"))?;
            let saved = service.save_model_provider(input).map_err(err)?;
            wakes.wake_all();
            worker::emit_changed(app);
            to_value(saved)
        }
        "model.deleteProvider" => {
            let id: String = field(&params, "id")?;
            let saved = service.delete_model_provider(&id).map_err(err)?;
            wakes.wake_all();
            worker::emit_changed(app);
            to_value(saved)
        }
        "model.saveAllocation" => {
            let input: ModelAllocationInput =
                serde_json::from_value(params).map_err(|e| format!("模型分配参数错误：{e}"))?;
            let saved = service.save_model_allocation(input).map_err(err)?;
            wakes.wake_all();
            worker::emit_changed(app);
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
        _ => Err(format!("未知的方法：{method}")),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{normalize_windows_local_path, sanitize_markdown_filename};

    #[test]
    fn sanitize_markdown_filename_handles_paths_and_invalid_chars() {
        assert_eq!(sanitize_markdown_filename(None), "dingtalkmate-tasks.md");
        assert_eq!(
            sanitize_markdown_filename(Some("")),
            "dingtalkmate-tasks.md"
        );
        assert_eq!(
            sanitize_markdown_filename(Some("...")),
            "dingtalkmate-tasks.md"
        );
        assert_eq!(
            sanitize_markdown_filename(Some(".md")),
            "dingtalkmate-tasks.md"
        );
        assert_eq!(sanitize_markdown_filename(Some(". . .foo.md")), "foo.md");
        assert_eq!(
            sanitize_markdown_filename(Some("../../etc/passwd")),
            "passwd.md"
        );
        assert_eq!(
            sanitize_markdown_filename(Some(r"C:\tmp\today:tasks?.md")),
            "todaytasks.md"
        );
        assert_eq!(
            sanitize_markdown_filename(Some("dingtalkmate-done-2026-12-31.md")),
            "dingtalkmate-done-2026-12-31.md"
        );
        assert_eq!(
            sanitize_markdown_filename(Some("日报-今天")),
            "日报-今天.md"
        );
        assert_eq!(
            sanitize_markdown_filename(Some("CON.md")),
            "dingtalkmate-tasks.md"
        );
        assert_eq!(
            sanitize_markdown_filename(Some("CON.2026.md")),
            "dingtalkmate-tasks.md"
        );
        assert_eq!(
            sanitize_markdown_filename(Some("nul .backup.md")),
            "dingtalkmate-tasks.md"
        );
        assert_eq!(
            sanitize_markdown_filename(Some("CONIN$.md")),
            "dingtalkmate-tasks.md"
        );
        assert_eq!(
            sanitize_markdown_filename(Some("COM0.md")),
            "dingtalkmate-tasks.md"
        );
        let long_cn = "测".repeat(100);
        let out = sanitize_markdown_filename(Some(&long_cn));
        assert!(out.ends_with(".md"));
        assert!(
            out.len() <= 163,
            "UTF-8 byte length should stay <= 163, got {}",
            out.len()
        );
    }

    #[test]
    fn normalize_windows_local_path_strips_verbatim_drive_and_blocks_unc() {
        assert_eq!(
            normalize_windows_local_path(Path::new(r"\\?\C:\Users\alice\Desktop")).unwrap(),
            Path::new(r"C:\Users\alice\Desktop")
        );
        assert!(normalize_windows_local_path(Path::new(r"\\?\UNC\server\share")).is_err());
        assert!(normalize_windows_local_path(Path::new(r"\\server\share")).is_err());
        assert!(normalize_windows_local_path(Path::new(r"\\.\PhysicalDrive0")).is_err());
        assert!(normalize_windows_local_path(Path::new(r"\\?\GLOBALROOT\Device")).is_err());
    }
}
