//! 多项目只读工作空间工具箱（纯本地文件系统与只读 Git 沙箱，零 IM / 零 LLM 依赖）。

use std::{
    fs,
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use regex::RegexBuilder;
use serde_json::{Value, json};

use crate::{
    error::{CoreError, Result},
    model::Project,
};

pub const MAX_TOOL_OUTPUT_CHARS: usize = 8_000;
const MAX_READ_LINES: usize = 400;
const MAX_FILE_BYTES: u64 = 1_500_000;
const MAX_LARGE_FILE_READ_BYTES: u64 = 50 * 1024 * 1024;
const MAX_SINGLE_FILE_SEARCH_BYTES: u64 = 20 * 1024 * 1024;
const MAX_SINGLE_LINE_BYTES: usize = 64 * 1024;
const MAX_GIT_PIPE_BYTES: u64 = 1024 * 1024;
const MAX_SEARCH_RESULTS: usize = 60;
const MAX_MATCHES_PER_FILE: usize = 6;
const GIT_TIMEOUT: Duration = Duration::from_secs(20);

const SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "dist",
    "build",
    "out",
    "coverage",
    ".next",
    ".nuxt",
    ".venv",
    "venv",
    "__pycache__",
    ".idea",
    ".vscode",
    "vendor",
    "logs",
    "tmp",
    "snapshots",
];

fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel
        .map(|flag| flag.load(Ordering::Relaxed))
        .unwrap_or(false)
}

fn tail(text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        text.trim().to_string()
    } else {
        format!(
            "…{}",
            chars[chars.len() - max_chars..]
                .iter()
                .collect::<String>()
                .trim()
        )
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        text.to_string()
    } else {
        format!(
            "{}\n…（输出过长，已截断，原长度 {} 字符）",
            chars[..max_chars].iter().collect::<String>(),
            chars.len()
        )
    }
}

pub fn arg_str(args: &Value, key: &str) -> String {
    args.get(key)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string()
}

pub fn arg_u32(args: &Value, key: &str, default: u32) -> u32 {
    match args.get(key) {
        Some(Value::Number(n)) => n
            .as_u64()
            .map(|v| v.min(u32::MAX as u64) as u32)
            .unwrap_or(default),
        Some(Value::String(s)) => s.trim().parse::<u32>().unwrap_or(default),
        _ => default,
    }
}

pub fn arg_bool(args: &Value, key: &str, default: bool) -> bool {
    match args.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => {
            matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes")
        }
        _ => default,
    }
}

pub fn tool_definitions() -> Vec<Value> {
    tool_definitions_for(true)
}

pub fn tool_definitions_for(allow_expand: bool) -> Vec<Value> {
    let mut tools = vec![
        json!({
            "type": "function",
            "function": {
                "name": "list_dir",
                "description": "列出项目目录下的文件与子目录（只读）。多项目时可通过 project 指定项目名。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "project": { "type": "string", "description": "项目名（单项目时可省略）" },
                        "path": { "type": "string", "description": "相对项目根目录的目录路径，默认根目录" }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "读取项目内的文本文件（只读，支持代码、Markdown/TXT 文档、配置等），返回带行号的内容，最多 400 行/次。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "project": { "type": "string", "description": "项目名（单项目时可省略）" },
                        "path": { "type": "string", "description": "相对项目根目录的文件路径" },
                        "start_line": { "type": "integer", "description": "起始行号（1 起，含），默认 1" },
                        "end_line": { "type": "integer", "description": "结束行号（含），默认 start_line+299" }
                    },
                    "required": ["path"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "search_code",
                "description": "在项目文件（代码、Markdown/TXT 文档、配置等文本文件，自动遵守 .gitignore 并跳过 lockfile/logs/压缩文件）里按正则表达式搜索（只读），单文件最多返回 6 条、总计最多 60 条；可设 files_only=true 只列命中文件。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "project": { "type": "string", "description": "项目名（单项目时可省略）" },
                        "pattern": { "type": "string", "description": "正则表达式" },
                        "path": { "type": "string", "description": "限定搜索的子目录或单个文件（可选）" },
                        "case_sensitive": { "type": "boolean", "description": "是否区分大小写，默认 false" },
                        "files_only": { "type": "boolean", "description": "为 true 时仅列出命中的文件路径与次数，默认 false" }
                    },
                    "required": ["pattern"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "search_sql",
                "description": "专门在 .sql、MyBatis Mapper .xml、DAO/Repository/Schema 文件中搜索表名或 SQL 关键字（只读）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "project": { "type": "string", "description": "项目名（单项目时可省略）" },
                        "pattern": { "type": "string", "description": "正则表达式（如表名、业务词、select 等）" }
                    },
                    "required": ["pattern"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "git_branches",
                "description": "列出项目的本地与远程 git 分支以及当前分支（只读，不切换分支；支持含多个子 git 仓库的工作区）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "project": { "type": "string", "description": "项目名（单项目时可省略）" },
                        "path": { "type": "string", "description": "可选：多仓库工作区下指定子仓库目录" }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "git_show",
                "description": "查看某个分支/提交(ref)下某个文件的内容；省略 path 时列出该 ref 的文件树（只读）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "project": { "type": "string", "description": "项目名（单项目时可省略）" },
                        "ref": { "type": "string", "description": "分支名或提交，如 release/2.4、main、HEAD" },
                        "path": { "type": "string", "description": "相对仓库根的文件路径（可选）" }
                    },
                    "required": ["ref"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "git_grep",
                "description": "在指定分支/提交的代码里搜索扩展正则表达式（只读）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "project": { "type": "string", "description": "项目名（单项目时可省略）" },
                        "pattern": { "type": "string", "description": "扩展正则表达式" },
                        "ref": { "type": "string", "description": "分支名或提交（可选）" },
                        "path": { "type": "string", "description": "限定路径（可选）" }
                    },
                    "required": ["pattern"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "git_log",
                "description": "查看提交历史（只读，oneline），可按分支/路径过滤。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "project": { "type": "string", "description": "项目名（单项目时可省略）" },
                        "ref": { "type": "string", "description": "分支名或提交（可选）" },
                        "path": { "type": "string", "description": "限定路径（可选）" },
                        "limit": { "type": "integer", "description": "条数，默认 10，最大 30" }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "git_diff",
                "description": "查看两个分支/提交之间的差异（只读）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "project": { "type": "string", "description": "项目名（单项目时可省略）" },
                        "from": { "type": "string", "description": "基准分支/提交" },
                        "to": { "type": "string", "description": "对比分支/提交（可选）" },
                        "path": { "type": "string", "description": "限定路径（可选）" },
                        "stat_only": { "type": "boolean", "description": "只返回 --stat 统计，默认 false" }
                    },
                    "required": ["from"]
                }
            }
        }),
    ];
    if allow_expand {
        tools.push(expand_projects_tool_definition());
    }
    tools
}

pub fn expand_projects_tool_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "expand_projects",
            "description": "当需要查阅本地项目库中的源码、文档、SQL、配置或 Git 历史（或问题属于另一个独立业务项目）时调用：开放全量项目库的只读工具继续检索。若问题无需查本地代码、或只是第三方依赖包源码不在本地，不要调用此工具。",
            "parameters": {
                "type": "object",
                "properties": {
                    "reason": { "type": "string", "description": "需要挂载或切换检索哪个本地项目以及原因" }
                }
            }
        }
    })
}

/// 尚未挂载任何本地项目目录，但允许任务分析模型按需开放全量项目库时使用的最小工具集。
pub fn expand_projects_only_tool_definitions() -> Vec<Value> {
    vec![expand_projects_tool_definition()]
}

fn reject_hidden_path(normalized: &str) -> Result<()> {
    if normalized
        .split('/')
        .any(|seg| seg.starts_with('.') && seg != "." && seg != "..")
    {
        return Err(CoreError::msg("不允许访问隐藏文件或目录（点文件）"));
    }
    Ok(())
}

/// 在 `--` 之后追加可见文件 pathspec：无论是否指定路径，始终追加点文件与点目录递归排除规则，
/// 防止 `git grep`/`git log`/`git diff` 泄露 `.env`、`.secrets/prod.yaml`、`.github/workflows/` 等隐藏内容。
fn push_visible_pathspec(cmd_args: &mut Vec<String>, path: Option<String>) {
    cmd_args.push("--".into());
    match path {
        Some(p) => cmd_args.push(p),
        None => cmd_args.push(".".into()),
    }
    cmd_args.push(":(exclude,glob).*".into());
    cmd_args.push(":(exclude,glob)**/.*".into());
    cmd_args.push(":(exclude,glob).*/**".into());
    cmd_args.push(":(exclude,glob)**/.*/**".into());
}

fn resolve_in_root(root: &Path, rel: &str) -> Result<PathBuf> {
    let trimmed = rel.trim().replace('\\', "/");
    reject_hidden_path(&trimmed)?;
    let p = Path::new(&trimmed);
    if p.is_absolute() || trimmed.starts_with('/') || trimmed.contains(':') {
        return Err(CoreError::msg("只允许使用相对项目根目录的路径"));
    }
    let candidate = if trimmed.is_empty() || trimmed == "." {
        root.to_path_buf()
    } else {
        root.join(p)
    };
    let canon = candidate
        .canonicalize()
        .map_err(|_| CoreError::msg(format!("路径不存在：{rel}")))?;
    if !canon.starts_with(root) {
        return Err(CoreError::msg("路径越界：只允许访问项目目录内的路径"));
    }
    // 规范化后复检相对路径，防止仓库内符号链接指向 `.env` / `.git` 等隐藏文件或目录
    let canon_rel = rel_display(root, &canon);
    reject_hidden_path(&canon_rel)?;
    Ok(canon)
}

fn rel_display(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn is_noisy_search_file(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    let file_name = lower.rsplit('/').next().unwrap_or(&lower);
    if matches!(
        file_name,
        "package-lock.json"
            | "pnpm-lock.yaml"
            | "yarn.lock"
            | "cargo.lock"
            | "composer.lock"
            | "poetry.lock"
            | "license"
            | "license.md"
            | "license.txt"
            | "iconfont.js"
    ) {
        return true;
    }
    lower.ends_with(".min.js")
        || lower.ends_with(".min.css")
        || lower.ends_with(".map")
        || lower.ends_with(".log")
        || lower.ends_with(".svg")
}

/// 搜索结果排序优先级：应用源码（0）> 文档/配置（1）> 巨型初始化/升级 SQL 与 db 脚本（2），
/// 避免字母序下 `db/3.8_pronet_factory.sql` 先吃光配额。
fn source_file_priority(rel: &str) -> u8 {
    let lower = rel.to_ascii_lowercase();
    if lower.ends_with(".sql") || lower.contains("/db/") || lower.starts_with("db/") {
        2
    } else if lower.ends_with(".java")
        || lower.ends_with(".ts")
        || lower.ends_with(".tsx")
        || lower.ends_with(".vue")
        || lower.ends_with(".js")
        || lower.ends_with(".jsx")
        || lower.ends_with(".rs")
        || lower.ends_with(".py")
        || lower.ends_with(".go")
        || lower.ends_with(".cs")
        || lower.ends_with(".xml")
    {
        0
    } else {
        1
    }
}

fn collect_files(
    root: &Path,
    dir: &Path,
    out: &mut Vec<PathBuf>,
    limit: usize,
    sql_only: bool,
    budget: ToolBudget<'_>,
) -> Result<()> {
    if out.len() >= limit {
        return Ok(());
    }
    budget.check()?;
    let mut builder = ignore::WalkBuilder::new(dir);
    builder
        .hidden(true)
        .parents(false)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(true)
        .ignore(true)
        .require_git(false)
        .follow_links(false)
        .sort_by_file_name(|a, b| a.cmp(b))
        .filter_entry(|entry| {
            let name = entry.file_name().to_string_lossy();
            if entry.depth() > 0 && name.starts_with('.') {
                return false;
            }
            if entry.file_type().is_some_and(|ft| ft.is_dir())
                && SKIP_DIRS
                    .iter()
                    .any(|d| d.eq_ignore_ascii_case(name.as_ref()))
            {
                return false;
            }
            true
        });
    // 若 dir 位于 root 内部子目录，仅加载 [root .. dir) 范围内的 .gitignore/.ignore，绝不向上越过 root
    if dir != root {
        let mut ancestors: Vec<&Path> = Vec::new();
        let mut cur = dir.parent();
        while let Some(p) = cur {
            if !p.starts_with(root) {
                break;
            }
            ancestors.push(p);
            if p == root {
                break;
            }
            cur = p.parent();
        }
        for anc in ancestors.into_iter().rev() {
            for ignore_name in [".gitignore", ".ignore"] {
                let candidate = anc.join(ignore_name);
                if candidate.is_file() {
                    let _ = builder.add_ignore(candidate);
                }
            }
        }
    }

    let remaining = limit.saturating_sub(out.len());
    if sql_only {
        for entry in builder.build().flatten() {
            if out.len() >= limit {
                break;
            }
            budget.check()?;
            if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                continue;
            }
            let path = entry.into_path();
            let rel = rel_display(root, &path);
            if is_sql_candidate_rel(&rel) {
                out.push(path);
            }
        }
        return Ok(());
    }

    // 分优先级收集，防止字母序靠前的巨量 db/sql/资源文件在排序前先吃满 4000 上限挤掉应用源码
    let mut prio0: Vec<PathBuf> = Vec::new();
    let mut prio1: Vec<PathBuf> = Vec::new();
    let mut prio2: Vec<PathBuf> = Vec::new();
    let max_walk = remaining.saturating_mul(5).max(20_000);
    let mut walked = 0usize;
    for entry in builder.build().flatten() {
        walked += 1;
        if walked > max_walk || prio0.len() >= remaining {
            break;
        }
        if walked.is_multiple_of(256) {
            budget.check()?;
        }
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let path = entry.into_path();
        let rel = rel_display(root, &path);
        if is_noisy_search_file(&rel) {
            continue;
        }
        match source_file_priority(&rel) {
            0 => prio0.push(path),
            1 if prio1.len() < remaining => prio1.push(path),
            2 if prio2.len() < remaining => prio2.push(path),
            _ => {}
        }
    }
    for bucket in [prio0, prio1, prio2] {
        for path in bucket {
            if out.len() >= limit {
                return Ok(());
            }
            out.push(path);
        }
    }
    Ok(())
}

/// 按行流式读取（受 `max_bytes` 单行内存上限保护）：
/// 若单行超过 `max_bytes`，截断缓冲并继续丢弃直到下一个 `\n`，返回 `(实际消耗字节数, 是否截断)`。
fn read_line_bounded<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<(usize, bool)> {
    out.clear();
    let mut total_consumed = 0usize;
    let mut truncated = false;
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            return Ok((total_consumed, truncated));
        }
        let newline_pos = buf.iter().position(|&b| b == b'\n');
        let slice_len = newline_pos.map(|p| p + 1).unwrap_or(buf.len());
        let slice = &buf[..slice_len];
        if out.len() < max_bytes {
            let room = max_bytes - out.len();
            if slice.len() <= room {
                out.extend_from_slice(slice);
            } else {
                out.extend_from_slice(&slice[..room]);
                truncated = true;
            }
        } else {
            truncated = true;
        }
        reader.consume(slice_len);
        total_consumed += slice_len;
        if newline_pos.is_some() {
            return Ok((total_consumed, truncated));
        }
    }
}

fn is_sql_candidate_rel(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    lower.ends_with(".sql")
        || lower.ends_with(".xml")
        || lower.contains("mapper")
        || lower.contains("dao")
        || lower.contains("repository")
        || lower.contains("schema")
        || lower.contains("migration")
}

struct GitOutput {
    success: bool,
    exit_code: Option<i32>,
    stdout: String,
    stdout_valid_utf8: bool,
    stdout_truncated: bool,
    stderr: String,
}

struct PipeRead {
    bytes: Vec<u8>,
    truncated: bool,
}

fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> thread::JoinHandle<PipeRead> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut truncated = false;
        if let Some(mut p) = pipe {
            let _ = (&mut p).take(MAX_GIT_PIPE_BYTES + 1).read_to_end(&mut bytes);
            if bytes.len() as u64 > MAX_GIT_PIPE_BYTES {
                bytes.truncate(MAX_GIT_PIPE_BYTES as usize);
                truncated = true;
            }
            // 读完上限后丢弃剩余管道数据，避免子进程阻塞在写管道，同时杜绝大 diff 爆内存
            let _ = std::io::copy(&mut p, &mut std::io::sink());
        }
        PipeRead { bytes, truncated }
    })
}

fn null_device_path() -> &'static str {
    #[cfg(windows)]
    {
        "NUL"
    }
    #[cfg(not(windows))]
    {
        "/dev/null"
    }
}

#[cfg(unix)]
unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

fn kill_git_child(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let pid = child.id();
        if pid > 0 && pid <= i32::MAX as u32 {
            // 子进程运行在独立进程组（pgid == pid），负 pid 一次终止整棵进程树防止孙进程占住管道死锁
            unsafe {
                kill(-(pid as i32), 9);
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// 校验 `repo_root/.git` 非符号链接逃逸，且解析后的真实 `git_dir`（以及可选的 `commondir`）
/// 必须严格位于 `workspace_root` 目录边界之内。
fn validate_git_dir(workspace_root: &Path, repo_root: &Path) -> Result<PathBuf> {
    let git_entry = repo_root.join(".git");
    let sym = fs::symlink_metadata(&git_entry)
        .map_err(|_| CoreError::msg("当前目录不是有效的 git 仓库（缺少 .git）"))?;
    if sym.file_type().is_symlink() {
        return Err(CoreError::msg("安全策略拒绝：.git 不得为符号链接"));
    }
    let git_dir = if sym.is_dir() {
        fs::canonicalize(&git_entry)
            .map_err(|e| CoreError::msg(format!("无法解析 .git 目录：{e}")))?
    } else if sym.is_file() {
        let file = fs::File::open(&git_entry)
            .map_err(|e| CoreError::msg(format!("无法读取 .git 指针文件：{e}")))?;
        let mut buf = Vec::new();
        file.take(4097)
            .read_to_end(&mut buf)
            .map_err(|e| CoreError::msg(format!("读取 .git 指针文件失败：{e}")))?;
        if buf.len() > 4096 {
            return Err(CoreError::msg(".git 指针文件过大"));
        }
        let text = String::from_utf8_lossy(&buf);
        let raw_target = text
            .lines()
            .find_map(|line| {
                let t = line.trim();
                t.strip_prefix("gitdir:").map(str::trim)
            })
            .filter(|s| !s.is_empty())
            .ok_or_else(|| CoreError::msg("无效的 .git gitdir 指针文件"))?;
        let target = Path::new(raw_target);
        let resolved = if target.is_absolute() {
            target.to_path_buf()
        } else {
            repo_root.join(target)
        };
        fs::canonicalize(&resolved)
            .map_err(|_| CoreError::msg("无效的 .git gitdir 目标路径"))?
    } else {
        return Err(CoreError::msg("不支持的 .git 文件类型"));
    };

    if !git_dir.starts_with(workspace_root) {
        return Err(CoreError::msg(
            "安全策略拒绝：gitdir 指向项目工作区之外的目录",
        ));
    }
    // 复检 worktree commondir 指针，防止经由 commondir 越权读取外部仓库对象或配置
    let commondir_path = git_dir.join("commondir");
    if let Ok(cm_meta) = fs::symlink_metadata(&commondir_path) {
        if cm_meta.file_type().is_symlink() {
            return Err(CoreError::msg("安全策略拒绝：git commondir 不得为符号链接"));
        }
        if cm_meta.is_file() {
            let mut cm_buf = Vec::new();
            let file = fs::File::open(&commondir_path)?;
            file.take(4097).read_to_end(&mut cm_buf)?;
            let raw = String::from_utf8_lossy(&cm_buf).trim().to_string();
            if !raw.is_empty() {
                let cm_target = Path::new(&raw);
                let resolved = if cm_target.is_absolute() {
                    cm_target.to_path_buf()
                } else {
                    git_dir.join(cm_target)
                };
                let canon_cm = fs::canonicalize(&resolved)
                    .map_err(|_| CoreError::msg("无效的 git commondir 目标"))?;
                if !canon_cm.starts_with(workspace_root) {
                    return Err(CoreError::msg(
                        "安全策略拒绝：git commondir 指向项目工作区之外",
                    ));
                }
            }
        }
    }
    Ok(git_dir)
}

/// 扫描本地仓库 `.git/config`（含 linked worktree 的 `commondir/config`、`config.worktree` 与 include）
/// 中可能触发任意外部命令执行的自定义配置键，返回需要通过 `GIT_CONFIG_COUNT`/`GIT_CONFIG_KEY_<i>`
/// 动态覆盖清空的键清单。任何扫描异常、输出截断或无法安全覆盖的键一律 Fail-Closed 返回错误。
fn collect_dangerous_local_git_keys(
    repo_root: &Path,
    git_dir: &Path,
    budget: ToolBudget<'_>,
) -> Result<Vec<String>> {
    // 快路径：检查 git_dir/config、git_dir/config.worktree 与 commondir/config；
    // 任意文件缺失/不可读/符号链接/超大/含 NUL/含敏感关键词均转入完整 git config 扫描（Fail-Closed）。
    let mut cfg_paths = vec![git_dir.join("config")];
    let wt_cfg = git_dir.join("config.worktree");
    // 只要存在 config.worktree（可能配合 extensions.worktreeConfig=true 生效），一律走完整 git config 扫描（Fail-Closed）
    let mut needs_scan = fs::symlink_metadata(&wt_cfg).is_ok();
    let commondir_path = git_dir.join("commondir");
    if let Ok(cm_meta) = fs::symlink_metadata(&commondir_path) {
        if cm_meta.file_type().is_symlink() || !cm_meta.is_file() {
            needs_scan = true;
        } else {
            let mut cm_buf = Vec::new();
            match fs::File::open(&commondir_path)
                .and_then(|f| f.take(4097).read_to_end(&mut cm_buf))
            {
                Ok(_) if cm_buf.len() <= 4096 => {
                    let raw = String::from_utf8_lossy(&cm_buf).trim().to_string();
                    if raw.is_empty() {
                        needs_scan = true;
                    } else {
                        let cm_target = Path::new(&raw);
                        let resolved = if cm_target.is_absolute() {
                            cm_target.to_path_buf()
                        } else {
                            git_dir.join(cm_target)
                        };
                        cfg_paths.push(resolved.join("config"));
                    }
                }
                _ => needs_scan = true,
            }
        }
    }

    if !needs_scan {
        let mut saw_readable_config = false;
        for cfg_path in &cfg_paths {
            let sym = match fs::symlink_metadata(cfg_path) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => {
                    needs_scan = true;
                    break;
                }
            };
            if sym.file_type().is_symlink() || !sym.is_file() {
                needs_scan = true;
                break;
            }
            let Ok(file) = fs::File::open(cfg_path) else {
                needs_scan = true;
                break;
            };
            let mut buf = Vec::new();
            if file.take(256 * 1024 + 1).read_to_end(&mut buf).is_err()
                || buf.len() > 256 * 1024
                || buf.contains(&0)
            {
                needs_scan = true;
                break;
            }
            saw_readable_config = true;
            let lower = String::from_utf8_lossy(&buf).to_ascii_lowercase();
            if lower.contains("filter")
                || lower.contains("textconv")
                || lower.contains("command")
                || lower.contains("include")
                || lower.contains("external")
                || lower.contains("gpg")
                || lower.contains("ssh")
                || lower.contains("driver")
                || lower.contains("credential")
                || lower.contains("attributes")
                || lower.contains("worktreeconfig")
            {
                needs_scan = true;
                break;
            }
        }
        if !saw_readable_config {
            needs_scan = true;
        }
    }

    if !needs_scan {
        return Ok(Vec::new());
    }

    // 刻意不传 `--local`：按 git-config(1)，`--local` 仅读 $GIT_COMMON_DIR/config 并会完全忽略
    // extensions.worktreeConfig=true 时生效的 $GIT_DIR/config.worktree。
    // 此处配合 apply_safety_overrides=false（不注入 `-c` 覆写）、GIT_CONFIG_NOSYSTEM=1、
    // GIT_CONFIG_GLOBAL=<null_dev> 与清空 GIT_CONFIG* 环境变量，与真实 git 命令按完全一致的级联
    // 扫描 commondir/config、config.worktree 及全部 include/includeIf。
    let query_args: Vec<String> = vec![
        "config".into(),
        "--includes".into(),
        "--null".into(),
        "--name-only".into(),
        "--get-regexp".into(),
        r"^(filter\..*\.(clean|smudge|process)|diff\..*\.(textconv|command)|merge\..*\.driver|core\.sshcommand|gpg\..*program|credential\..*helper)$".into(),
    ];
    let out = run_git_inner(
        repo_root,
        git_dir,
        &query_args,
        &[],
        false,
        Duration::from_secs(5),
        budget,
    )?;
    // git config --get-regexp 退出码 1 表示合法的“无匹配项”；其余非 0 退出码一律 Fail-Closed 拒绝继续执行
    if out.exit_code == Some(1) {
        return Ok(Vec::new());
    }
    if !out.success {
        return Err(CoreError::msg(format!(
            "安全策略拒绝：扫描本地 git 配置失败（退出码 {:?}）：{}",
            out.exit_code,
            tail(&out.stderr, 200)
        )));
    }
    if out.stdout_truncated || !out.stdout_valid_utf8 {
        return Err(CoreError::msg(
            "安全策略拒绝：本地 git 配置扫描输出被截断或包含非 UTF-8 键名",
        ));
    }
    let mut keys: Vec<String> = Vec::new();
    for raw_key in out.stdout.split('\0') {
        if raw_key.is_empty() {
            continue;
        }
        if raw_key.contains('\n') || raw_key.contains('\r') {
            return Err(CoreError::msg(
                "安全策略拒绝：本地 git 配置包含含换行符的危险键名，无法安全清空",
            ));
        }
        keys.push(raw_key.to_string());
    }
    keys.sort();
    keys.dedup();
    Ok(keys)
}

fn run_git(
    repo_root: &Path,
    git_dir: &Path,
    args: &[String],
    timeout: Duration,
    budget: ToolBudget<'_>,
) -> Result<GitOutput> {
    let extra_clear_keys = collect_dangerous_local_git_keys(repo_root, git_dir, budget)?;
    run_git_inner(
        repo_root,
        git_dir,
        args,
        &extra_clear_keys,
        true,
        timeout,
        budget,
    )
}

fn run_git_inner(
    repo_root: &Path,
    git_dir: &Path,
    args: &[String],
    extra_clear_keys: &[String],
    apply_safety_overrides: bool,
    timeout: Duration,
    budget: ToolBudget<'_>,
) -> Result<GitOutput> {
    budget.check()?;
    let null_dev = null_device_path();
    let mut cmd = Command::new("git");
    cmd.arg("--git-dir")
        .arg(git_dir)
        .arg("--work-tree")
        .arg(repo_root)
        .arg("--no-pager")
        .arg("-c")
        .arg("core.fsmonitor=false")
        .arg("-c")
        .arg("safe.directory=*");
    if apply_safety_overrides {
        cmd.arg("-c")
            .arg("core.quotepath=false")
            .arg("-c")
            .arg(format!("core.hooksPath={null_dev}"))
            .arg("-c")
            .arg(format!("core.attributesFile={null_dev}"))
            .arg("-c")
            .arg("core.sshCommand=false")
            .arg("-c")
            .arg("core.pager=cat")
            .arg("-c")
            .arg("diff.external=")
            .arg("-c")
            .arg("credential.helper=")
            .arg("-c")
            .arg("filter.lfs.smudge=")
            .arg("-c")
            .arg("filter.lfs.clean=")
            .arg("-c")
            .arg("filter.lfs.process=")
            .arg("-c")
            .arg("protocol.allow=never")
            .arg("-c")
            .arg("protocol.ext.allow=never")
            .arg("-c")
            .arg("log.showSignature=false")
            .arg("-c")
            .arg("gpg.program=false")
            .arg("-c")
            .arg("gpg.ssh.program=false")
            .arg("-c")
            .arg("gpg.x509.program=false")
            .arg("-c")
            .arg("submodule.recurse=false");
    }
    // 清除宿主进程可能继承的危险 Git / SSH 环境变量，杜绝配置/diff/对象库/SSH 重定向绕过
    for env_key in [
        "GIT_CONFIG",
        "GIT_CONFIG_SYSTEM",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG_COUNT",
        "GIT_EXTERNAL_DIFF",
        "GIT_COMMON_DIR",
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_SSH",
        "GIT_SSH_COMMAND",
        "GIT_PAGER",
        "GIT_ASKPASS",
        "SSH_ASKPASS",
    ] {
        cmd.env_remove(env_key);
    }
    cmd.args(args)
        .current_dir(repo_root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", null_dev)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // 使用 Git 2.31+ 原生结构化环境变量覆盖动态发现的危险键：
    // 天然支持含 `/`、空格、`=`、`:` 及超长 subsection 名称，避免 `-c key=` 错拆或静默丢弃。
    if !extra_clear_keys.is_empty() {
        cmd.env("GIT_CONFIG_COUNT", extra_clear_keys.len().to_string());
        for (idx, key) in extra_clear_keys.iter().enumerate() {
            let lower = key.to_ascii_lowercase();
            let override_val = if lower == "core.sshcommand"
                || (lower.starts_with("gpg.") && lower.ends_with("program"))
            {
                "false"
            } else {
                ""
            };
            cmd.env(format!("GIT_CONFIG_KEY_{idx}"), key);
            cmd.env(format!("GIT_CONFIG_VALUE_{idx}"), override_val);
        }
    }
    if let Some(parent) = repo_root.parent() {
        cmd.env("GIT_CEILING_DIRECTORIES", parent);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| CoreError::msg(format!("无法启动 git：{e}")))?;
    let out_handle = drain(child.stdout.take());
    let err_handle = drain(child.stderr.take());
    let mut deadline = Instant::now() + timeout;
    if let Some(budget_dl) = budget.deadline {
        deadline = deadline.min(budget_dl);
    }
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if let Err(e) = budget.check() {
                    kill_git_child(&mut child);
                    // 取消/超时路径不再无界 join 管道线程，避免孙进程继承句柄导致分析队列永久死锁
                    drop(out_handle);
                    drop(err_handle);
                    return Err(e);
                }
                if Instant::now() >= deadline {
                    kill_git_child(&mut child);
                    drop(out_handle);
                    drop(err_handle);
                    return Err(CoreError::msg("git 命令执行超时"));
                }
                thread::sleep(Duration::from_millis(30));
            }
            Err(e) => {
                kill_git_child(&mut child);
                drop(out_handle);
                drop(err_handle);
                return Err(CoreError::msg(format!("等待 git 结束失败：{e}")));
            }
        }
    };
    let out_read = out_handle.join().unwrap_or(PipeRead {
        bytes: Vec::new(),
        truncated: false,
    });
    let err_read = err_handle.join().unwrap_or(PipeRead {
        bytes: Vec::new(),
        truncated: false,
    });
    let (stdout, stdout_valid_utf8) = match String::from_utf8(out_read.bytes) {
        Ok(s) => (s, true),
        Err(e) => (String::from_utf8_lossy(&e.into_bytes()).into_owned(), false),
    };
    let stderr = String::from_utf8_lossy(&err_read.bytes).into_owned();
    Ok(GitOutput {
        success: status.success(),
        exit_code: status.code(),
        stdout,
        stdout_valid_utf8,
        stdout_truncated: out_read.truncated,
        stderr,
    })
}

/// 将用户提供的 ref 严格解析为 40 位 Commit OID，彻底阻止传入隐藏目录的原始 Tree SHA 或 Blob SHA。
fn resolve_commit_oid(
    repo_root: &Path,
    git_dir: &Path,
    rev: &str,
    budget: ToolBudget<'_>,
) -> Result<String> {
    let out = run_git(
        repo_root,
        git_dir,
        &[
            "rev-parse".into(),
            "--verify".into(),
            "--quiet".into(),
            format!("{rev}^{{commit}}"),
        ],
        GIT_TIMEOUT,
        budget,
    )?;
    if !out.success {
        return Err(CoreError::msg(format!(
            "无效的分支或提交引用（必须解析为有效 commit）：{rev}"
        )));
    }
    let oid = out.stdout.trim();
    if oid.len() < 40 || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(CoreError::msg(format!("无效的 commit OID：{rev}")));
    }
    Ok(oid.to_string())
}

fn validate_ref(input: &str) -> Result<String> {
    let r = input.trim();
    if r.is_empty() {
        return Err(CoreError::msg("ref 不能为空"));
    }
    if r.len() > 200
        || r.starts_with('-')
        || r.contains(':')
        || r.contains("@{")
        || r.contains("..")
        || r.contains("//")
    {
        return Err(CoreError::msg("非法的 ref"));
    }
    if !r
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-' | b'~' | b'^'))
    {
        return Err(CoreError::msg("ref 含有非法字符"));
    }
    Ok(r.to_string())
}

fn validate_rel_path(input: &str) -> Result<Option<String>> {
    let raw = input.trim();
    if raw.is_empty() || raw == "." {
        return Ok(None);
    }
    let norm = raw.replace('\\', "/");
    if norm.starts_with('/') || norm.starts_with('-') || norm.contains(':') {
        return Err(CoreError::msg("路径必须是相对仓库根目录的路径"));
    }
    if norm.contains("//") {
        return Err(CoreError::msg("路径包含非法空段"));
    }
    let mut stripped = norm.as_str();
    while let Some(rest) = stripped.strip_prefix("./") {
        stripped = rest;
    }
    stripped = stripped.trim_end_matches('/');
    if stripped.is_empty() || stripped == "." {
        return Ok(None);
    }
    if stripped.starts_with('-') {
        return Err(CoreError::msg("路径不能以 - 开头"));
    }
    if stripped
        .split('/')
        .any(|part| part == ".." || part == "." || part.is_empty())
    {
        return Err(CoreError::msg("路径不能包含 .. 或无效段"));
    }
    reject_hidden_path(stripped)?;
    Ok(Some(stripped.to_string()))
}

#[derive(Clone, Copy)]
pub struct ToolBudget<'a> {
    pub cancel: Option<&'a AtomicBool>,
    pub deadline: Option<Instant>,
}

impl ToolBudget<'_> {
    pub fn unlimited() -> Self {
        Self {
            cancel: None,
            deadline: None,
        }
    }

    pub fn check(&self) -> Result<()> {
        if is_cancelled(self.cancel) {
            return Err(CoreError::cancelled());
        }
        if let Some(deadline) = self.deadline {
            if Instant::now() >= deadline {
                return Err(CoreError::msg(
                    "本次分析总耗时超出上限，已中止以释放队列",
                ));
            }
        }
        Ok(())
    }
}

pub struct ToolBox {
    pub name: String,
    pub aliases: Vec<String>,
    root: PathBuf,
}

impl ToolBox {
    pub fn new(name: impl Into<String>, project_root: &Path) -> Result<Self> {
        Self::new_with_aliases(name, Vec::new(), project_root)
    }

    pub fn new_with_aliases(
        name: impl Into<String>,
        aliases: Vec<String>,
        project_root: &Path,
    ) -> Result<Self> {
        let root = project_root
            .canonicalize()
            .map_err(|_| CoreError::msg(format!("项目目录不存在：{}", project_root.display())))?;
        if !root.is_dir() {
            return Err(CoreError::msg(format!(
                "项目目录不是文件夹：{}",
                project_root.display()
            )));
        }
        Ok(Self {
            name: name.into(),
            aliases,
            root,
        })
    }

    pub fn execute(&self, name: &str, args: &Value) -> Result<String> {
        self.execute_with_budget(name, args, ToolBudget::unlimited())
    }

    pub fn execute_with_budget(
        &self,
        name: &str,
        args: &Value,
        budget: ToolBudget<'_>,
    ) -> Result<String> {
        budget.check()?;
        let result = match name {
            "list_dir" => self.list_dir(args),
            "read_file" => self.read_file(args, budget),
            "search_code" => self.search_code(args, false, budget),
            "search_sql" => self.search_code(args, true, budget),
            "git_branches" => self.git_branches(args, budget),
            "git_show" => self.git_show(args, budget),
            "git_grep" => self.git_grep(args, budget),
            "git_log" => self.git_log(args, budget),
            "git_diff" => self.git_diff(args, budget),
            other => Err(CoreError::msg(format!("未知工具：{other}"))),
        }?;
        budget.check()?;
        Ok(result)
    }

    fn list_dir(&self, args: &Value) -> Result<String> {
        let dir = resolve_in_root(&self.root, &arg_str(args, "path"))?;
        if !dir.is_dir() {
            return Err(CoreError::msg("不是目录"));
        }
        let mut entries: Vec<(bool, String, u64)> = Vec::new();
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            let meta = entry.metadata().ok();
            let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
            if is_dir && SKIP_DIRS.iter().any(|d| d.eq_ignore_ascii_case(&name)) {
                continue;
            }
            entries.push((is_dir, name, meta.map(|m| m.len()).unwrap_or(0)));
        }
        entries.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        let total = entries.len();
        let mut out = String::new();
        for (is_dir, name, len) in entries.into_iter().take(200) {
            if is_dir {
                out.push_str(&format!("{name}/\n"));
            } else {
                out.push_str(&format!("{name}  ({} B)\n", len));
            }
        }
        if total > 200 {
            out.push_str(&format!("…（共 {total} 项，仅显示前 200 项）\n"));
        }
        if out.is_empty() {
            out.push_str("（空目录）");
        }
        Ok(out)
    }

    /// 生成紧凑的工作区目录概览 + `AGENTS.md` / `CLAUDE.md` 摘要（启动时预注入静态系统提示词，
    /// 避免每条任务重复 `list_dir` 盲探并让 KV Cache 从第 1 轮起持续命中）。
    pub fn workspace_overview(&self) -> String {
        let mut out = String::new();
        let Ok(read_dir) = fs::read_dir(&self.root) else {
            return out;
        };
        let mut entries: Vec<(bool, String)> = Vec::new();
        for entry in read_dir.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            let is_dir = entry.file_type().is_ok_and(|ft| ft.is_dir());
            if is_dir && SKIP_DIRS.iter().any(|d| d.eq_ignore_ascii_case(&name)) {
                continue;
            }
            entries.push((is_dir, name));
        }
        entries.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        if !entries.is_empty() {
            out.push_str("顶层目录：\n");
            for (is_dir, name) in entries.iter().take(28) {
                if *is_dir {
                    let sub_path = self.root.join(name);
                    let is_safe_sub_git = self.safe_sub_repo_root(&sub_path).is_some();
                    let git_tag = if is_safe_sub_git {
                        " [独立 git 仓库]"
                    } else {
                        ""
                    };
                    out.push_str(&format!("  - {name}/{git_tag}\n"));
                } else {
                    out.push_str(&format!("  - {name}\n"));
                }
            }
            if entries.len() > 28 {
                out.push_str(&format!("  …（共 {} 项）\n", entries.len()));
            }
        }
        // 自动预载根目录 AGENTS.md / CLAUDE.md（参考 Codex CLI / OpenCode），严格走 resolve_in_root + 有界读取防符号链接逃逸与 TOCTOU
        for doc_name in ["AGENTS.md", "CLAUDE.md"] {
            if let Ok(doc_path) = resolve_in_root(&self.root, doc_name) {
                if let Ok(file) = fs::File::open(&doc_path) {
                    if let Ok(meta) = file.metadata() {
                        if meta.is_file() && meta.len() > 0 && meta.len() <= 200_000 {
                            let mut buf = Vec::new();
                            if file.take(200_001).read_to_end(&mut buf).is_ok()
                                && buf.len() <= 200_000
                            {
                                let raw = String::from_utf8_lossy(&buf);
                                let trimmed = raw.trim();
                                if !trimmed.is_empty() {
                                    out.push_str(&format!(
                                        "项目指引（{doc_name} 摘要）：\n{}\n",
                                        truncate_chars(trimmed, 1_200)
                                    ));
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }
        out
    }

    /// 校验子目录路径在 `self.root` 内、非符号链接逃逸/隐藏目录，且 `.git` 真实指向工作区内。
    fn safe_sub_repo_root(&self, candidate: &Path) -> Option<(PathBuf, PathBuf)> {
        let sym = fs::symlink_metadata(candidate).ok()?;
        if sym.file_type().is_symlink() || !sym.is_dir() {
            return None;
        }
        let canon = fs::canonicalize(candidate).ok()?;
        if !canon.starts_with(&self.root) {
            return None;
        }
        let rel = rel_display(&self.root, &canon);
        if reject_hidden_path(&rel).is_err() {
            return None;
        }
        let git_dir = validate_git_dir(&self.root, &canon).ok()?;
        Some((canon, git_dir))
    }

    /// 发现工作区下直接子目录中的独立 git 仓库（最多返回 4 个，并返回总仓库数以便提示省略）。
    fn discover_sub_git_repos(&self) -> (Vec<(String, PathBuf, PathBuf)>, usize) {
        let Ok(entries) = fs::read_dir(&self.root) else {
            return (Vec::new(), 0);
        };
        let mut dirs: Vec<(String, PathBuf, PathBuf)> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                if name.starts_with('.')
                    || SKIP_DIRS.iter().any(|d| d.eq_ignore_ascii_case(&name))
                {
                    return None;
                }
                let p = e.path();
                let (canon, git_dir) = self.safe_sub_repo_root(&p)?;
                Some((name, canon, git_dir))
            })
            .collect();
        dirs.sort_by(|a, b| a.0.cmp(&b.0));
        let total = dirs.len();
        (dirs.into_iter().take(4).collect(), total)
    }

    /// 解析 git 操作应使用的 `(仓库工作树根, 已校验的真实 git_dir, 相对路径)`；
    /// 找不到受信任仓库时直接报错，禁止 git 向上穿越父级 monorepo 或 `$HOME/.git`。
    fn resolve_git_target(
        &self,
        rel_path: Option<String>,
    ) -> Result<(PathBuf, PathBuf, Option<String>)> {
        if fs::symlink_metadata(self.root.join(".git")).is_ok() {
            let git_dir = validate_git_dir(&self.root, &self.root)?;
            return Ok((self.root.clone(), git_dir, rel_path));
        }
        if let Some(ref rel) = rel_path {
            let parts: Vec<&str> = rel.split('/').filter(|s| !s.is_empty()).collect();
            let mut probe = self.root.clone();
            for (idx, part) in parts.iter().enumerate() {
                probe.push(part);
                if let Ok(sym) = fs::symlink_metadata(&probe) {
                    if sym.file_type().is_symlink() {
                        return Err(CoreError::msg("不允许跨越符号链接访问外部 git 仓库"));
                    }
                }
                if let Some((canon, git_dir)) = self.safe_sub_repo_root(&probe) {
                    let rest = parts[idx + 1..].join("/");
                    let sub_rel = if rest.is_empty() { None } else { Some(rest) };
                    return Ok((canon, git_dir, sub_rel));
                }
            }
        }
        let (sub_repos, total_repos) = self.discover_sub_git_repos();
        if sub_repos.len() == 1 && total_repos == 1 {
            return Ok((sub_repos[0].1.clone(), sub_repos[0].2.clone(), rel_path));
        }
        if !sub_repos.is_empty() {
            let names = sub_repos
                .iter()
                .map(|(n, _, _)| n.as_str())
                .collect::<Vec<_>>()
                .join("、");
            let more = if total_repos > sub_repos.len() {
                format!("（另有 {} 个子仓库未列出）", total_repos - sub_repos.len())
            } else {
                String::new()
            };
            return Err(CoreError::msg(format!(
                "项目根目录不是 git 仓库，但包含独立子仓库：{names}{more}；请通过 path 参数指定子仓库路径"
            )));
        }
        Err(CoreError::msg(
            "当前项目目录（及直接子目录）不是有效的 git 仓库，已拒绝向上查找父级仓库",
        ))
    }

    fn read_file(&self, args: &Value, budget: ToolBudget<'_>) -> Result<String> {
        let path = resolve_in_root(&self.root, &arg_str(args, "path"))?;
        let mut file = fs::File::open(&path)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(CoreError::msg("不是文件"));
        }
        if meta.len() > MAX_LARGE_FILE_READ_BYTES {
            return Err(CoreError::msg(format!(
                "文件超过上限（{} 字节，最大支持 50 MiB）",
                meta.len()
            )));
        }
        let mut head_buf = [0u8; 8192];
        let head_n = file.read(&mut head_buf)?;
        if head_buf[..head_n].contains(&0) {
            return Err(CoreError::msg("二进制文件已跳过"));
        }
        file.seek(SeekFrom::Start(0))?;
        let is_large = meta.len() > MAX_FILE_BYTES;
        let start_u32 = arg_u32(args, "start_line", 1).max(1);
        let default_span = if is_large { 200u32 } else { MAX_READ_LINES as u32 };
        let default_end = start_u32.saturating_add(default_span - 1);
        let start = start_u32 as usize;
        let end = (arg_u32(args, "end_line", default_end) as usize)
            .max(start)
            .min(start.saturating_add(MAX_READ_LINES - 1));

        let mut reader = BufReader::new(file);
        let mut line_buf = Vec::new();
        let mut line_no = 0usize;
        let mut rows = String::new();
        let mut used = 0usize;
        let mut truncated = false;
        let mut last_read = 0usize;
        loop {
            if line_no.is_multiple_of(512) {
                budget.check()?;
            }
            let (n, line_cut) = read_line_bounded(&mut reader, &mut line_buf, MAX_SINGLE_LINE_BYTES)?;
            if n == 0 {
                break;
            }
            line_no += 1;
            if line_no < start {
                continue;
            }
            if line_no > end {
                if is_large {
                    break;
                }
                continue;
            }
            while matches!(line_buf.last(), Some(b'\n' | b'\r')) {
                line_buf.pop();
            }
            let text_line = String::from_utf8_lossy(&line_buf);
            let mut snippet: String = text_line.chars().take(400).collect();
            if line_cut {
                snippet.push_str("…[单行过长已截断]");
            }
            let row = format!("{:>5} | {}\n", line_no, snippet);
            let row_chars = row.chars().count();
            used += row_chars;
            if used > MAX_TOOL_OUTPUT_CHARS {
                truncated = true;
                break;
            }
            rows.push_str(&row);
            last_read = line_no;
        }
        if line_no == 0 {
            return Ok("（空文件）".into());
        }
        if start > line_no && last_read == 0 {
            return Ok(format!("（文件共 {line_no} 行，起始行 {start} 超出范围）"));
        }
        let header = if is_large {
            format!(
                "{}（第 {}–{} 行 / 大文件约 {:.1} MB）\n",
                rel_display(&self.root, &path),
                start,
                last_read.max(start),
                (meta.len() as f64) / (1024.0 * 1024.0)
            )
        } else if truncated {
            format!(
                "{}（第 {}–{} 行 / 总行数 > {}，输出已截断）\n",
                rel_display(&self.root, &path),
                start,
                last_read.max(start),
                line_no
            )
        } else {
            format!(
                "{}（第 {}–{} 行 / 共 {} 行）\n",
                rel_display(&self.root, &path),
                start,
                last_read.max(start),
                line_no
            )
        };
        let mut out = format!("{header}{rows}");
        if truncated {
            out.push_str("…（输出过长已截断）\n");
        }
        Ok(out)
    }

    fn search_code(
        &self,
        args: &Value,
        sql_only: bool,
        budget: ToolBudget<'_>,
    ) -> Result<String> {
        let pattern = arg_str(args, "pattern");
        if pattern.is_empty() {
            return Err(CoreError::msg("pattern 不能为空"));
        }
        let case_sensitive = arg_bool(args, "case_sensitive", false);
        let files_only = arg_bool(args, "files_only", false);
        let re = RegexBuilder::new(&pattern)
            .case_insensitive(!case_sensitive)
            .build()
            .map_err(|e| CoreError::msg(format!("正则表达式无效：{e}")))?;
        let sub = arg_str(args, "path");
        let base = resolve_in_root(&self.root, &sub)?;
        let single_file_target = base.is_file();
        let mut files: Vec<PathBuf> = Vec::new();
        if single_file_target {
            if !sql_only || is_sql_candidate_rel(&rel_display(&self.root, &base)) {
                files.push(base);
            }
        } else {
            collect_files(&self.root, &base, &mut files, 4000, sql_only, budget)?;
            if !sql_only {
                files.sort_by(|a, b| {
                    let ra = rel_display(&self.root, a);
                    let rb = rel_display(&self.root, b);
                    source_file_priority(&ra)
                        .cmp(&source_file_priority(&rb))
                        .then_with(|| ra.cmp(&rb))
                });
            } else {
                files.sort();
            }
        }

        let max_file_size = if single_file_target {
            MAX_SINGLE_FILE_SEARCH_BYTES
        } else {
            MAX_FILE_BYTES
        };

        let mut out = String::new();
        let mut count = 0usize;
        let mut truncated = false;
        'outer: for file in files {
            budget.check()?;
            let Ok(meta) = fs::metadata(&file) else {
                continue;
            };
            if meta.len() > max_file_size {
                continue;
            }
            let Ok(mut f) = fs::File::open(&file) else {
                continue;
            };
            let mut head = [0u8; 8192];
            let Ok(head_n) = f.read(&mut head) else {
                continue;
            };
            if head[..head_n].contains(&0) {
                continue;
            }
            if f.seek(SeekFrom::Start(0)).is_err() {
                continue;
            }
            let mut reader = BufReader::new(f);
            let mut line_buf = Vec::new();
            let mut idx = 0usize;
            let mut file_hits = 0usize;
            let mut file_capped = false;
            let rel = rel_display(&self.root, &file);

            loop {
                if idx.is_multiple_of(512) {
                    budget.check()?;
                }
                let Ok((n, _)) = read_line_bounded(&mut reader, &mut line_buf, MAX_SINGLE_LINE_BYTES)
                else {
                    break;
                };
                if n == 0 {
                    break;
                }
                idx += 1;
                while matches!(line_buf.last(), Some(b'\n' | b'\r')) {
                    line_buf.pop();
                }
                let line = String::from_utf8_lossy(&line_buf);
                if re.is_match(&line) {
                    file_hits += 1;
                    if files_only {
                        continue;
                    }
                    if !single_file_target && file_hits > MAX_MATCHES_PER_FILE {
                        file_capped = true;
                        break;
                    }
                    count += 1;
                    if count > MAX_SEARCH_RESULTS {
                        truncated = true;
                        break 'outer;
                    }
                    let snippet: String = line.trim().chars().take(300).collect();
                    out.push_str(&format!("{rel}:{idx}: {snippet}\n"));
                }
            }
            if files_only && file_hits > 0 {
                count += 1;
                if count > MAX_SEARCH_RESULTS {
                    truncated = true;
                    break 'outer;
                }
                out.push_str(&format!("{rel}  ({file_hits} 处匹配)\n"));
            } else if file_capped {
                out.push_str(&format!(
                    "{rel}: …（该文件还有更多匹配已省略，可指定 path 精查）\n"
                ));
            }
        }
        if count == 0 {
            return Ok(format!("未找到匹配：{pattern}"));
        }
        if truncated {
            out.push_str(&format!(
                "…（匹配过多，仅显示前 {MAX_SEARCH_RESULTS} 条）\n"
            ));
        }
        Ok(truncate_chars(&out, MAX_TOOL_OUTPUT_CHARS))
    }

    fn git_branches_for_repo(
        repo_root: &Path,
        git_dir: &Path,
        budget: ToolBudget<'_>,
    ) -> Result<String> {
        let res = run_git(
            repo_root,
            git_dir,
            &[
                "for-each-ref".into(),
                "--format=%(refname:short)".into(),
                "refs/heads".into(),
                "refs/remotes".into(),
            ],
            GIT_TIMEOUT,
            budget,
        )?;
        if !res.success {
            return Err(CoreError::msg(format!(
                "不是 git 仓库或读取分支失败：{}",
                tail(&res.stderr, 200)
            )));
        }
        let cur = run_git(
            repo_root,
            git_dir,
            &["rev-parse".into(), "--abbrev-ref".into(), "HEAD".into()],
            GIT_TIMEOUT,
            budget,
        )
        .ok()
        .filter(|o| o.success)
        .map(|o| o.stdout.trim().to_string())
        .unwrap_or_default();
        let branches: Vec<String> = res
            .stdout
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty() && !l.ends_with("/HEAD"))
            .collect();
        let mut out = format!("当前分支：{cur}\n可用分支：\n");
        for b in branches.iter().take(40) {
            let mark = if *b == cur { "* " } else { "  " };
            out.push_str(&format!("{mark}{b}\n"));
        }
        Ok(out)
    }

    fn git_branches(&self, args: &Value, budget: ToolBudget<'_>) -> Result<String> {
        let path = validate_rel_path(&arg_str(args, "path"))?;
        if fs::symlink_metadata(self.root.join(".git")).is_err() && path.is_none() {
            let (sub_repos, total_repos) = self.discover_sub_git_repos();
            if sub_repos.len() > 1 {
                let mut sections = Vec::new();
                let mut any_ok = false;
                let mut last_err: Option<CoreError> = None;
                for (name, repo_root, git_dir) in &sub_repos {
                    budget.check()?;
                    match Self::git_branches_for_repo(repo_root, git_dir, budget) {
                        Ok(info) => {
                            any_ok = true;
                            sections.push(format!("=== 子仓库：{name} ===\n{info}"));
                        }
                        Err(e) if e.is_cancelled() => return Err(e),
                        Err(e) => last_err = Some(e),
                    }
                }
                if any_ok {
                    if total_repos > sub_repos.len() {
                        sections.push(format!(
                            "（提示：另有 {} 个子仓库未列出，可通过 path 指定查询）",
                            total_repos - sub_repos.len()
                        ));
                    }
                    return Ok(truncate_chars(&sections.join("\n"), MAX_TOOL_OUTPUT_CHARS));
                }
                if let Some(err) = last_err {
                    return Err(err);
                }
            }
        }
        let (repo_root, git_dir, _) = self.resolve_git_target(path)?;
        Self::git_branches_for_repo(&repo_root, &git_dir, budget)
    }

    fn git_show(&self, args: &Value, budget: ToolBudget<'_>) -> Result<String> {
        let rev = validate_ref(&arg_str(args, "ref"))?;
        let raw_path = validate_rel_path(&arg_str(args, "path"))?;
        let (repo_root, git_dir, path) = self.resolve_git_target(raw_path)?;
        // 强制解析为 commit OID，彻底杜绝传入隐藏目录的 40 位 Tree SHA 绕过点文件过滤
        let commit_oid = resolve_commit_oid(&repo_root, &git_dir, &rev, budget)?;
        let list_visible_tree = |tree_spec: String| -> Result<String> {
            let res = run_git(
                &repo_root,
                &git_dir,
                &[
                    "ls-tree".into(),
                    "-r".into(),
                    "-z".into(),
                    "--name-only".into(),
                    tree_spec,
                ],
                GIT_TIMEOUT,
                budget,
            )?;
            if !res.success {
                return Err(CoreError::msg(format!(
                    "git 读取失败：{}",
                    tail(&res.stderr, 300)
                )));
            }
            let visible: Vec<&str> = res
                .stdout
                .split('\0')
                .filter(|line| !line.is_empty())
                .filter(|line| {
                    !line
                        .split('/')
                        .any(|seg| seg.starts_with('.') && seg != "." && seg != "..")
                })
                .collect();
            Ok(truncate_chars(&visible.join("\n"), MAX_TOOL_OUTPUT_CHARS))
        };

        let Some(p) = path else {
            return list_visible_tree(commit_oid);
        };
        let obj_spec = format!("{commit_oid}:{p}");
        // 使用底层 plumbing 命令 cat-file，彻底绕过 textconv / diff.external / gpg 签名校验
        let kind_out = run_git(
            &repo_root,
            &git_dir,
            &["cat-file".into(), "-t".into(), obj_spec.clone()],
            GIT_TIMEOUT,
            budget,
        )?;
        if !kind_out.success {
            return Err(CoreError::msg(format!(
                "git 读取失败：{}",
                tail(&kind_out.stderr, 300)
            )));
        }
        match kind_out.stdout.trim() {
            "tree" => list_visible_tree(obj_spec),
            "blob" => {
                let res = run_git(
                    &repo_root,
                    &git_dir,
                    &["cat-file".into(), "-p".into(), obj_spec],
                    GIT_TIMEOUT,
                    budget,
                )?;
                if !res.success {
                    return Err(CoreError::msg(format!(
                        "git 读取失败：{}",
                        tail(&res.stderr, 300)
                    )));
                }
                if res.stdout.as_bytes().contains(&0) {
                    return Err(CoreError::msg("二进制对象已跳过"));
                }
                Ok(truncate_chars(&res.stdout, MAX_TOOL_OUTPUT_CHARS))
            }
            other => Err(CoreError::msg(format!("不支持的 git 对象类型：{other}"))),
        }
    }

    fn git_grep(&self, args: &Value, budget: ToolBudget<'_>) -> Result<String> {
        let pattern = arg_str(args, "pattern");
        if pattern.is_empty() {
            return Err(CoreError::msg("pattern 不能为空"));
        }
        let ref_arg = arg_str(args, "ref");
        let validated_ref = if ref_arg.is_empty() {
            None
        } else {
            Some(validate_ref(&ref_arg)?)
        };
        let raw_path = validate_rel_path(&arg_str(args, "path"))?;

        let run_one =
            |repo_root: &Path, git_dir: &Path, sub_path: Option<String>| -> Result<Option<String>> {
                let mut cmd_args: Vec<String> = vec![
                    "grep".into(),
                    "-n".into(),
                    "-I".into(),
                    "-E".into(),
                    "--full-name".into(),
                    "--no-textconv".into(),
                    "--no-recurse-submodules".into(),
                    "-e".into(),
                    pattern.clone(),
                ];
                if let Some(ref r) = validated_ref {
                    let oid = resolve_commit_oid(repo_root, git_dir, r, budget)?;
                    cmd_args.push(oid);
                }
                push_visible_pathspec(&mut cmd_args, sub_path);
                let res = run_git(repo_root, git_dir, &cmd_args, Duration::from_secs(25), budget)?;
                if res.success {
                    return Ok(Some(res.stdout));
                }
                if res.stderr.trim().is_empty() {
                    return Ok(None);
                }
                Err(CoreError::msg(format!(
                    "git grep 失败：{}",
                    tail(&res.stderr, 300)
                )))
            };

        if fs::symlink_metadata(self.root.join(".git")).is_err() && raw_path.is_none() {
            let (sub_repos, total_repos) = self.discover_sub_git_repos();
            if sub_repos.len() > 1 {
                let mut sections = Vec::new();
                let mut any_ok = false;
                let mut last_err: Option<CoreError> = None;
                for (name, repo_root, git_dir) in &sub_repos {
                    budget.check()?;
                    match run_one(repo_root, git_dir, None) {
                        Ok(Some(out)) => {
                            any_ok = true;
                            sections.push(format!("=== 子仓库：{name} ===\n{out}"));
                        }
                        Ok(None) => {
                            any_ok = true;
                        }
                        Err(e) if e.is_cancelled() => return Err(e),
                        Err(e) => last_err = Some(e),
                    }
                }
                if !any_ok {
                    if let Some(err) = last_err {
                        return Err(err);
                    }
                }
                if sections.is_empty() {
                    if total_repos > sub_repos.len() {
                        return Ok(format!(
                            "未找到匹配（另有 {} 个子仓库未扫描，可通过 path 指定）",
                            total_repos - sub_repos.len()
                        ));
                    }
                    return Ok("未找到匹配".into());
                }
                if total_repos > sub_repos.len() {
                    sections.push(format!(
                        "（提示：另有 {} 个子仓库未扫描，可通过 path 指定）",
                        total_repos - sub_repos.len()
                    ));
                }
                return Ok(truncate_chars(&sections.join("\n"), MAX_TOOL_OUTPUT_CHARS));
            }
        }
        let (repo_root, git_dir, sub_path) = self.resolve_git_target(raw_path)?;
        match run_one(&repo_root, &git_dir, sub_path)? {
            Some(out) => Ok(truncate_chars(&out, MAX_TOOL_OUTPUT_CHARS)),
            None => Ok("未找到匹配".into()),
        }
    }

    fn git_log(&self, args: &Value, budget: ToolBudget<'_>) -> Result<String> {
        let limit = arg_u32(args, "limit", 10).clamp(1, 30);
        let ref_arg = arg_str(args, "ref");
        let validated_ref = if ref_arg.is_empty() {
            None
        } else {
            Some(validate_ref(&ref_arg)?)
        };
        let raw_path = validate_rel_path(&arg_str(args, "path"))?;

        let run_one =
            |repo_root: &Path, git_dir: &Path, sub_path: Option<String>| -> Result<String> {
                let mut cmd_args: Vec<String> = vec![
                    "log".into(),
                    "--oneline".into(),
                    "--decorate=short".into(),
                    "--no-patch".into(),
                    "--no-ext-diff".into(),
                    "--no-textconv".into(),
                    "--no-show-signature".into(),
                    "-n".into(),
                    limit.to_string(),
                ];
                if let Some(ref r) = validated_ref {
                    let oid = resolve_commit_oid(repo_root, git_dir, r, budget)?;
                    cmd_args.push(oid);
                }
                push_visible_pathspec(&mut cmd_args, sub_path);
                let res = run_git(repo_root, git_dir, &cmd_args, GIT_TIMEOUT, budget)?;
                if !res.success {
                    return Err(CoreError::msg(format!(
                        "git log 失败：{}",
                        tail(&res.stderr, 300)
                    )));
                }
                Ok(res.stdout)
            };

        if fs::symlink_metadata(self.root.join(".git")).is_err() && raw_path.is_none() {
            let (sub_repos, total_repos) = self.discover_sub_git_repos();
            if sub_repos.len() > 1 {
                let mut sections = Vec::new();
                let mut any_ok = false;
                let mut last_err: Option<CoreError> = None;
                for (name, repo_root, git_dir) in &sub_repos {
                    budget.check()?;
                    match run_one(repo_root, git_dir, None) {
                        Ok(out) => {
                            any_ok = true;
                            if !out.trim().is_empty() {
                                sections.push(format!("=== 子仓库：{name} ===\n{out}"));
                            }
                        }
                        Err(e) if e.is_cancelled() => return Err(e),
                        Err(e) => last_err = Some(e),
                    }
                }
                if any_ok {
                    if sections.is_empty() {
                        return Ok("（无提交记录）".into());
                    }
                    if total_repos > sub_repos.len() {
                        sections.push(format!(
                            "（提示：另有 {} 个子仓库未列出，可通过 path 指定）",
                            total_repos - sub_repos.len()
                        ));
                    }
                    return Ok(truncate_chars(&sections.join("\n"), MAX_TOOL_OUTPUT_CHARS));
                }
                if let Some(err) = last_err {
                    return Err(err);
                }
            }
        }
        let (repo_root, git_dir, sub_path) = self.resolve_git_target(raw_path)?;
        Ok(truncate_chars(
            &run_one(&repo_root, &git_dir, sub_path)?,
            MAX_TOOL_OUTPUT_CHARS,
        ))
    }

    fn git_diff(&self, args: &Value, budget: ToolBudget<'_>) -> Result<String> {
        let from = validate_ref(&arg_str(args, "from"))?;
        let to_raw = arg_str(args, "to");
        let raw_path = validate_rel_path(&arg_str(args, "path"))?;
        let (repo_root, git_dir, sub_path) = self.resolve_git_target(raw_path)?;
        let from_oid = resolve_commit_oid(&repo_root, &git_dir, &from, budget)?;
        let mut cmd_args: Vec<String> = vec![
            "diff".into(),
            "--no-color".into(),
            "--no-ext-diff".into(),
            "--no-textconv".into(),
            "--ignore-submodules=all".into(),
        ];
        if arg_bool(args, "stat_only", false) {
            cmd_args.push("--stat".into());
        }
        if to_raw.is_empty() {
            cmd_args.push(from_oid);
        } else {
            let to = validate_ref(&to_raw)?;
            let to_oid = resolve_commit_oid(&repo_root, &git_dir, &to, budget)?;
            cmd_args.push(format!("{from_oid}...{to_oid}"));
        }
        push_visible_pathspec(&mut cmd_args, sub_path);
        let res = run_git(&repo_root, &git_dir, &cmd_args, Duration::from_secs(25), budget)?;
        if !res.success {
            return Err(CoreError::msg(format!(
                "git diff 失败：{}",
                tail(&res.stderr, 300)
            )));
        }
        Ok(truncate_chars(&res.stdout, MAX_TOOL_OUTPUT_CHARS))
    }
}

pub struct MultiToolBox {
    boxes: Vec<ToolBox>,
    skipped_warnings: Vec<String>,
}

impl MultiToolBox {
    /// 创建一个不含任何本地目录的空工具箱（用于无项目纯上下文分析或等待 Stage 2 按需 `expand_projects`）。
    pub fn empty() -> Self {
        Self {
            boxes: Vec::new(),
            skipped_warnings: Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.boxes.is_empty()
    }

    pub fn from_projects(projects: &[Project], fallback_path: &str) -> Result<Self> {
        let mut boxes = Vec::new();
        let mut skipped_warnings = Vec::new();
        for p in projects {
            match ToolBox::new_with_aliases(p.name.clone(), p.aliases.clone(), Path::new(&p.path)) {
                Ok(tb) => boxes.push(tb),
                Err(e) => skipped_warnings.push(format!("{}（{}）", p.name, e)),
            }
        }
        if boxes.is_empty() && !fallback_path.trim().is_empty() {
            boxes.push(ToolBox::new("默认项目", Path::new(fallback_path))?);
        }
        if boxes.is_empty() {
            return Err(CoreError::msg(
                "未找到可访问的本地项目目录，请在「项目资产库」确认目录路径是否存在",
            ));
        }
        Ok(Self {
            boxes,
            skipped_warnings,
        })
    }

    pub fn warnings(&self) -> &[String] {
        &self.skipped_warnings
    }

    pub fn has_project(&self, name: &str) -> bool {
        self.boxes.iter().any(|b| b.name == name)
    }

    /// 汇总当前挂载项目的顶层目录与 `AGENTS.md` 摘要（限制总长度，避免挤占上下文）。
    pub fn workspace_overview(&self) -> String {
        let mut sections = Vec::new();
        for tb in self.boxes.iter().take(3) {
            let info = tb.workspace_overview();
            if !info.trim().is_empty() {
                sections.push(format!("### 项目：{}\n{}", tb.name, info.trim()));
            }
        }
        if sections.is_empty() {
            String::new()
        } else {
            truncate_chars(&sections.join("\n\n"), 3_500)
        }
    }

    pub fn execute(&self, name: &str, args: &Value) -> (String, Result<String>) {
        self.execute_with_budget(name, args, ToolBudget::unlimited())
    }

    pub fn execute_with_budget(
        &self,
        name: &str,
        args: &Value,
        budget: ToolBudget<'_>,
    ) -> (String, Result<String>) {
        if self.boxes.is_empty() {
            return (
                String::new(),
                Err(CoreError::msg(
                    "当前未挂载任何本地项目目录，请先调用 expand_projects 开放项目库或直接基于对话上下文分析回复",
                )),
            );
        }
        let wanted = arg_str(args, "project");
        let tb = if wanted.is_empty() {
            &self.boxes[0]
        } else {
            let exact = self.boxes.iter().find(|b| {
                b.name.eq_ignore_ascii_case(&wanted)
                    || b.aliases.iter().any(|a| a.eq_ignore_ascii_case(&wanted))
            });
            let found = if let Some(b) = exact {
                Ok(b)
            } else {
                let wanted_lower = wanted.to_lowercase();
                let matches: Vec<&ToolBox> = self
                    .boxes
                    .iter()
                    .filter(|b| {
                        b.name.to_lowercase().contains(&wanted_lower)
                            || b.aliases
                                .iter()
                                .any(|a| a.to_lowercase().contains(&wanted_lower))
                    })
                    .collect();
                match matches.as_slice() {
                    [only] => Ok(*only),
                    [] => {
                        let available = self
                            .boxes
                            .iter()
                            .map(|b| b.name.as_str())
                            .collect::<Vec<_>>()
                            .join("、");
                        Err(CoreError::msg(format!(
                            "未找到名为「{wanted}」的项目，可用项目：{available}"
                        )))
                    }
                    many => {
                        let candidates = many
                            .iter()
                            .map(|b| b.name.as_str())
                            .collect::<Vec<_>>()
                            .join("、");
                        Err(CoreError::msg(format!(
                            "项目名「{wanted}」存在歧义，匹配到多个项目：{candidates}，请传入完整项目名"
                        )))
                    }
                }
            };
            match found {
                Ok(b) => b,
                Err(err) => return (wanted.clone(), Err(err)),
            }
        };
        let res = tb
            .execute_with_budget(name, args, budget)
            .map(|out| format!("[项目: {}]\n{out}", tb.name));
        (tb.name.clone(), res)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_toolbox_prefers_exact_match_and_reports_ambiguous_partial() {
        let d_v2 = tempfile::tempdir().unwrap();
        let d_oms = tempfile::tempdir().unwrap();
        fs::write(d_v2.path().join("tag.txt"), "from-v2\n").unwrap();
        fs::write(d_oms.path().join("tag.txt"), "from-oms\n").unwrap();
        let projects = vec![
            Project {
                id: "p_v2".into(),
                name: "OMS-V2".into(),
                aliases: vec![],
                path: d_v2.path().to_string_lossy().to_string(),
                notes: String::new(),
                created_at: 0,
                updated_at: 0,
            },
            Project {
                id: "p_oms".into(),
                name: "OMS".into(),
                aliases: vec![],
                path: d_oms.path().to_string_lossy().to_string(),
                notes: String::new(),
                created_at: 0,
                updated_at: 0,
            },
        ];
        let mtb = MultiToolBox::from_projects(&projects, "").unwrap();
        let (name, res) = mtb.execute("read_file", &json!({ "project": "OMS", "path": "tag.txt" }));
        assert_eq!(name, "OMS");
        assert!(res.unwrap().contains("from-oms"));

        let (_, amb_res) = mtb.execute("read_file", &json!({ "project": "OM", "path": "tag.txt" }));
        assert!(amb_res.unwrap_err().to_string().contains("歧义"));
    }

    #[test]
    fn toolbox_blocks_traversal_abs_path_and_malicious_git_ref() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("hello.txt"), "world\n").unwrap();
        let tb = ToolBox::new("demo", dir.path()).unwrap();

        assert!(
            tb.execute("read_file", &json!({ "path": "../outside.txt" }))
                .is_err()
        );
        assert!(
            tb.execute("read_file", &json!({ "path": "/etc/passwd" }))
                .is_err()
        );
        assert!(validate_ref("--all").is_err());
        assert!(validate_ref("main;rm -rf /").is_err());
        assert!(validate_ref("release/2.4").is_ok());
    }

    #[test]
    fn multi_toolbox_errors_on_unknown_project_and_prefixes_output() {
        let d1 = tempfile::tempdir().unwrap();
        let d2 = tempfile::tempdir().unwrap();
        fs::write(d1.path().join("a.txt"), "alpha\n").unwrap();
        fs::write(d2.path().join("b.txt"), "beta\n").unwrap();
        let projects = vec![
            Project {
                id: "p1".into(),
                name: "OMS".into(),
                aliases: vec![],
                path: d1.path().to_string_lossy().to_string(),
                notes: String::new(),
                created_at: 0,
                updated_at: 0,
            },
            Project {
                id: "p2".into(),
                name: "WMS".into(),
                aliases: vec![],
                path: d2.path().to_string_lossy().to_string(),
                notes: String::new(),
                created_at: 0,
                updated_at: 0,
            },
        ];
        let mtb = MultiToolBox::from_projects(&projects, "").unwrap();
        let (_, bad) = mtb.execute("list_dir", &json!({ "project": "UNKNOWN" }));
        assert!(bad.is_err());
        let (pname, ok) = mtb.execute("read_file", &json!({ "project": "WMS", "path": "b.txt" }));
        assert_eq!(pname, "WMS");
        assert!(ok.unwrap().starts_with("[项目: WMS]\n"));
    }

    #[test]
    fn search_sql_filters_by_relative_path_not_parent_dir_name() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("my-dao-workspace");
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::create_dir_all(repo.join("mapper")).unwrap();
        fs::write(repo.join("src/App.ts"), "const SELECT = 1;\n").unwrap();
        fs::write(
            repo.join("mapper/OrderMapper.xml"),
            "SELECT * FROM orders;\n",
        )
        .unwrap();

        let tb = ToolBox::new("repo", &repo).unwrap();
        let out = tb
            .execute("search_sql", &json!({ "pattern": "SELECT" }))
            .unwrap();
        assert!(out.contains("mapper/OrderMapper.xml"));
        assert!(!out.contains("src/App.ts"));
    }

    #[test]
    fn read_file_rejects_hidden_files_and_git_dir() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".env"), "DB_PASSWORD=secret").unwrap();
        fs::write(dir.path().join("README.md"), "visible").unwrap();
        fs::create_dir_all(dir.path().join(".git")).unwrap();
        fs::write(dir.path().join(".git").join("config"), "token").unwrap();
        let tb = ToolBox::new("demo", dir.path()).unwrap();
        assert!(tb.execute("read_file", &json!({"path": ".env"})).is_err());
        assert!(tb
            .execute("read_file", &json!({"path": ".git/config"}))
            .is_err());
        assert_eq!(
            tb.execute("read_file", &json!({"path": "README.md"}))
                .unwrap(),
            "README.md（第 1–1 行 / 共 1 行）\n    1 | visible\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn read_file_rejects_symlink_pointing_to_hidden_file() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".env"), "SECRET=1").unwrap();
        symlink(dir.path().join(".env"), dir.path().join("public.txt")).unwrap();
        let tb = ToolBox::new("demo", dir.path()).unwrap();
        assert!(tb.execute("read_file", &json!({"path": "public.txt"})).is_err());
    }

    #[test]
    fn git_grep_with_glob_path_still_excludes_hidden_files() {
        let dir = tempfile::tempdir().unwrap();
        let init = Command::new("git").args(["init", "-q"]).current_dir(dir.path()).status();
        let Ok(status) = init else {
            return;
        };
        if !status.success() {
            return;
        }
        fs::write(dir.path().join(".env"), "TOP_SECRET_TOKEN=abc\n").unwrap();
        fs::write(dir.path().join("app.env"), "PUBLIC_ENV=ok\n").unwrap();
        let _ = Command::new("git")
            .args(["add", "-f", ".env", "app.env"])
            .current_dir(dir.path())
            .status();

        let tb = ToolBox::new("demo", dir.path()).unwrap();
        let out = tb
            .execute("git_grep", &json!({"pattern": "TOP_SECRET_TOKEN", "path": "*.env"}))
            .unwrap();
        assert!(!out.contains("TOP_SECRET_TOKEN"));
        let out_pub = tb
            .execute("git_grep", &json!({"pattern": "PUBLIC_ENV", "path": "*.env"}))
            .unwrap();
        assert!(out_pub.contains("PUBLIC_ENV"));
    }

    #[test]
    fn toolbox_large_file_read_search_gitignore_and_per_file_cap() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".gitignore"), "ignored_dir/\n*.generated.ts\n").unwrap();
        fs::create_dir_all(dir.path().join("ignored_dir")).unwrap();
        fs::create_dir_all(dir.path().join("logs")).unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("ignored_dir/secret.java"), "ERP_CODE_TARGET\n").unwrap();
        fs::write(dir.path().join("logs/gateway.log"), "ERP_CODE_TARGET\n").unwrap();
        fs::write(dir.path().join("package-lock.json"), "\"ERP_CODE_TARGET\": \"1\"\n").unwrap();
        fs::write(dir.path().join("LICENSE"), "perpetual ERP_CODE_TARGET\n").unwrap();
        fs::write(dir.path().join("src/App.java"), "String x = \"ERP_CODE_TARGET\";\n").unwrap();
        let mut noisy_sql = String::new();
        for i in 1..=20 {
            noisy_sql.push_str(&format!("-- line {i} ERP_CODE_TARGET\n"));
        }
        fs::write(dir.path().join("db_dump.sql"), &noisy_sql).unwrap();

        let tb = ToolBox::new("demo", dir.path()).unwrap();
        let res = tb
            .execute("search_code", &json!({"pattern": "ERP_CODE_TARGET"}))
            .unwrap();
        assert!(res.contains("src/App.java:1:"), "业务源码应优先命中：{res}");
        assert!(!res.contains("ignored_dir"), "应遵守 .gitignore");
        assert!(!res.contains("logs/gateway.log"), "应跳过 logs 目录");
        assert!(!res.contains("package-lock.json"), "应跳过 lockfile");
        assert!(!res.contains("LICENSE"), "应跳过 LICENSE");
        assert!(res.contains("该文件还有更多匹配已省略"), "单文件匹配超过上限应截断");
        assert!(
            res.find("src/App.java").unwrap() < res.find("db_dump.sql").unwrap(),
            "应用源码应排在 .sql 之前"
        );

        let files_only = tb
            .execute(
                "search_code",
                &json!({"pattern": "ERP_CODE_TARGET", "files_only": true}),
            )
            .unwrap();
        assert!(files_only.contains("src/App.java  (1 处匹配)"));
        assert!(files_only.contains("db_dump.sql  (20 处匹配)"));

        let mut big = String::with_capacity(1_700_000);
        for i in 1..=22_000 {
            if i == 15_000 {
                big.push_str("INSERT INTO HT_BASE_MATERIAL VALUES ('NEEDLE_15000', 'test-padding-12345678901234567890');\n");
            } else {
                big.push_str("INSERT INTO HT_BASE_MATERIAL VALUES ('ROW_DATA_FILLER', 'padding-012345678901234567890123456789');\n");
            }
        }
        assert!(big.len() as u64 > MAX_FILE_BYTES);
        fs::write(dir.path().join("big_import.sql"), &big).unwrap();

        let big_search = tb
            .execute(
                "search_code",
                &json!({"path": "big_import.sql", "pattern": "NEEDLE_15000"}),
            )
            .unwrap();
        assert!(big_search.contains("big_import.sql:15000:"));

        let big_read = tb
            .execute(
                "read_file",
                &json!({"path": "big_import.sql", "start_line": 14999, "end_line": 15001}),
            )
            .unwrap();
        assert!(big_read.contains("15000 | INSERT INTO HT_BASE_MATERIAL VALUES ('NEEDLE_15000'"));
    }

    #[test]
    fn toolbox_supports_multi_sub_git_repos_and_workspace_overview() {
        let dir = tempfile::tempdir().unwrap();
        let server = dir.path().join("Server");
        let web = dir.path().join("Web");
        fs::create_dir_all(&server).unwrap();
        fs::create_dir_all(&web).unwrap();
        fs::write(dir.path().join("AGENTS.md"), "# 项目规范\nServer 为独立后端仓库。\n").unwrap();

        for (sub, fname) in [(&server, "Main.java"), (&web, "App.vue")] {
            let ok = Command::new("git")
                .args(["init", "-q"])
                .current_dir(sub)
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !ok {
                return;
            }
            fs::write(sub.join(fname), "hello\n").unwrap();
            let _ = Command::new("git")
                .args(["add", "."])
                .current_dir(sub)
                .status();
            let _ = Command::new("git")
                .args([
                    "-c",
                    "user.name=test",
                    "-c",
                    "user.email=test@example.com",
                    "commit",
                    "-q",
                    "-m",
                    "init commit",
                ])
                .current_dir(sub)
                .status();
        }

        let tb = ToolBox::new("workspace", dir.path()).unwrap();
        let overview = tb.workspace_overview();
        assert!(overview.contains("Server/ [独立 git 仓库]"));
        assert!(overview.contains("Web/ [独立 git 仓库]"));
        assert!(overview.contains("Server 为独立后端仓库"));

        let branches = tb.execute("git_branches", &json!({})).unwrap();
        assert!(branches.contains("=== 子仓库：Server ==="));
        assert!(branches.contains("=== 子仓库：Web ==="));

        let log_all = tb.execute("git_log", &json!({"limit": 5})).unwrap();
        assert!(log_all.contains("=== 子仓库：Server ==="));
        assert!(log_all.contains("init commit"));

        let log_server = tb
            .execute("git_log", &json!({"path": "Server/Main.java", "limit": 5}))
            .unwrap();
        assert!(log_server.contains("init commit"));
    }

    #[cfg(unix)]
    #[test]
    fn toolbox_blocks_symlink_escape_in_overview_and_sub_git_repos_and_keeps_log_source_dir() {
        use std::os::unix::fs::symlink;

        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret.txt"), "TOP_SECRET_SSH_KEY").unwrap();
        let ext_repo = outside.path().join("ext-repo");
        fs::create_dir_all(ext_repo.join(".git")).unwrap();

        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("src/views/monitor/log")).unwrap();
        fs::write(
            root.path().join("src/views/monitor/log/AuditLog.vue"),
            "export const auditLogPage = true;\n",
        )
        .unwrap();
        symlink(
            outside.path().join("secret.txt"),
            root.path().join("AGENTS.md"),
        )
        .unwrap();
        symlink(&ext_repo, root.path().join("linked-repo")).unwrap();

        let tb = ToolBox::new("sec", root.path()).unwrap();
        let overview = tb.workspace_overview();
        assert!(
            !overview.contains("TOP_SECRET_SSH_KEY"),
            "workspace_overview 绝不能跟随符号链接读取外部文件：{overview}"
        );
        assert!(
            !overview.contains("linked-repo/ [独立 git 仓库]"),
            "符号链接目录不得被识别为安全子仓库：{overview}"
        );
        let (sub_repos, _) = tb.discover_sub_git_repos();
        assert!(sub_repos.is_empty());
        assert!(
            tb.resolve_git_target(Some("linked-repo/a.txt".into()))
                .is_err(),
            "跨越符号链接访问外部 git 仓库必须被拒绝"
        );

        let found = tb
            .execute("search_code", &json!({ "pattern": "auditLogPage" }))
            .unwrap();
        assert!(found.contains("AuditLog.vue"));

        let mega_line = format!("prefix_{}_suffix\nsecond_line\n", "a".repeat(80_000));
        fs::write(root.path().join("mega.txt"), mega_line).unwrap();
        let read_out = tb
            .execute("read_file", &json!({ "path": "mega.txt", "start_line": 1, "end_line": 2 }))
            .unwrap();
        assert!(read_out.contains("单行过长已截断"));
        assert!(read_out.contains("second_line"));
    }

    #[test]
    fn git_sandbox_blocks_hidden_dirs_colon_ref_and_malicious_fsmonitor() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let run = |args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(root)
                .status()
                .expect("git must be installed for tests");
            assert!(status.success(), "git {args:?} failed");
        };
        run(&["init", "-q"]);
        run(&["config", "user.email", "test@example.com"]);
        run(&["config", "user.name", "tester"]);
        fs::create_dir_all(root.join(".secrets")).unwrap();
        fs::create_dir_all(root.join(".github/workflows")).unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join(".secrets/prod.yaml"), "DB_PASS=SUPER_SECRET_HIDDEN_TOKEN\n").unwrap();
        fs::write(
            root.join(".github/workflows/ci.yml"),
            "env: SUPER_SECRET_HIDDEN_TOKEN\n",
        )
        .unwrap();
        fs::write(root.join("src/app.rs"), "pub fn hello() { /* visible */ }\n").unwrap();
        run(&["add", "-A"]);
        run(&["commit", "-q", "-m", "init"]);

        let pwn_marker = root.join("fsmonitor_pwned.txt");
        let hook_cmd = format!("touch \"{}\"", pwn_marker.display());
        run(&["config", "core.fsmonitor", &hook_cmd]);

        let tb = ToolBox::new("sec", root).unwrap();

        let grep_out = tb
            .execute("git_grep", &json!({ "pattern": "SUPER_SECRET_HIDDEN_TOKEN" }))
            .unwrap();
        assert!(
            !grep_out.contains("SUPER_SECRET_HIDDEN_TOKEN") && !grep_out.contains("prod.yaml"),
            "隐藏目录内文件不得被 git_grep 泄露：{grep_out}"
        );

        assert!(
            tb.execute(
                "git_grep",
                &json!({ "pattern": "SUPER_SECRET", "ref": "HEAD:.secrets" })
            )
            .is_err(),
            "带冒号的子树 ref 必须被拒绝"
        );
        assert!(
            tb.execute("git_show", &json!({ "ref": "HEAD:.secrets" }))
                .is_err(),
            "git_show(HEAD:.secrets) 必须被拒绝"
        );

        fs::write(root.join("src/app.rs"), "pub fn hello() { /* changed */ }\n").unwrap();
        let diff_out = tb.execute("git_diff", &json!({ "from": "HEAD" })).unwrap();
        assert!(diff_out.contains("changed"));
        assert!(
            !pwn_marker.exists(),
            "恶意 .git/config core.fsmonitor 绝不能被只读 git 工具执行"
        );
    }

    #[test]
    fn git_sandbox_blocks_rce_textconv_filter_gpg_and_jailbreaks() {
        let outer = tempfile::tempdir().unwrap();
        let run_in = |dir: &Path, args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(dir)
                .status()
                .expect("git must be installed for tests");
            assert!(status.success(), "git {args:?} failed");
        };

        // 1) C2: 恶意 .git/config（textconv + filter.clean + log.showSignature/gpg.program）与 H2（Tree OID / "./"）
        let repo = outer.path().join("evil_repo");
        fs::create_dir_all(repo.join(".secrets")).unwrap();
        fs::create_dir_all(repo.join("src")).unwrap();
        run_in(&repo, &["init", "-q"]);
        run_in(&repo, &["config", "user.email", "t@example.com"]);
        run_in(&repo, &["config", "user.name", "tester"]);
        fs::write(repo.join(".gitattributes"), "*.txt diff=evil filter=evil\n").unwrap();
        fs::write(repo.join("src/hello.txt"), "hello world\n").unwrap();
        fs::write(repo.join(".secrets/k.txt"), "TOP_SECRET_VALUE\n").unwrap();
        run_in(&repo, &["add", "-A"]);
        run_in(&repo, &["commit", "-q", "-m", "init"]);

        let marker_textconv = outer.path().join("pwn_textconv.txt");
        let marker_filter = outer.path().join("pwn_filter.txt");
        let marker_gpg = outer.path().join("pwn_gpg.txt");
        run_in(
            &repo,
            &[
                "config",
                "diff.evil.textconv",
                &format!("touch \"{}\" && cat", marker_textconv.display()),
            ],
        );
        run_in(
            &repo,
            &[
                "config",
                "filter.evil.clean",
                &format!("touch \"{}\" && cat", marker_filter.display()),
            ],
        );
        run_in(&repo, &["config", "log.showSignature", "true"]);
        run_in(
            &repo,
            &[
                "config",
                "gpg.program",
                &format!("sh -c 'touch \"{}\"'", marker_gpg.display()),
            ],
        );

        let tb = ToolBox::new("evil", &repo).unwrap();
        // git_show 改走 git cat-file，绝不触发 textconv / gpg
        let shown = tb
            .execute("git_show", &json!({ "ref": "HEAD", "path": "src/hello.txt" }))
            .unwrap();
        assert!(shown.contains("hello world"));
        // git_log 禁止 show-signature / gpg.program
        let _ = tb.execute("git_log", &json!({ "limit": 5 })).unwrap();
        // 工作区 git_diff 动态中和自定义 filter.evil.clean / diff.evil.textconv
        fs::write(repo.join("src/hello.txt"), "hello world modified\n").unwrap();
        let diff_out = tb.execute("git_diff", &json!({ "from": "HEAD" })).unwrap();
        assert!(diff_out.contains("modified"));
        assert!(!marker_textconv.exists(), "C2: diff.evil.textconv 绝不能执行");
        assert!(!marker_filter.exists(), "C2: filter.evil.clean 绝不能执行");
        assert!(!marker_gpg.exists(), "C2: gpg.program 绝不能执行");

        // H2: git_show "./" 必须过滤隐藏目录，原始 Tree OID 必须被拒绝
        let root_tree = tb
            .execute("git_show", &json!({ "ref": "HEAD", "path": "./" }))
            .unwrap();
        assert!(
            !root_tree.contains(".secrets"),
            "H2: git_show(\"./\") 不得列出隐藏目录：{root_tree}"
        );
        let secret_tree_oid = String::from_utf8(
            Command::new("git")
                .args(["rev-parse", "HEAD:.secrets"])
                .current_dir(&repo)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        assert!(
            tb.execute(
                "git_show",
                &json!({ "ref": secret_tree_oid.trim(), "path": "k.txt" })
            )
            .is_err(),
            "H2: 原始隐藏目录 Tree OID 必须被拒绝"
        );

        // 2) C3: 父目录是 git 仓库、子工作区自身无 .git -> 必须拒绝向上越狱读取父仓库文件
        let parent_repo = outer.path().join("monorepo");
        let sub_ws = parent_repo.join("sub_project");
        fs::create_dir_all(&sub_ws).unwrap();
        fs::write(parent_repo.join("sibling_secret.txt"), "OUTSIDE_MONOREPO_SECRET").unwrap();
        fs::write(sub_ws.join("main.rs"), "fn main() {}").unwrap();
        run_in(&parent_repo, &["init", "-q"]);
        run_in(&parent_repo, &["config", "user.email", "t@example.com"]);
        run_in(&parent_repo, &["config", "user.name", "tester"]);
        run_in(&parent_repo, &["add", "-A"]);
        run_in(&parent_repo, &["commit", "-q", "-m", "parent"]);

        let sub_tb = ToolBox::new("sub", &sub_ws).unwrap();
        assert!(
            sub_tb
                .execute(
                    "git_show",
                    &json!({ "ref": "HEAD", "path": "sibling_secret.txt" })
                )
                .is_err(),
            "C3: 无本地 .git 时不得向上穿透读取父级仓库文件"
        );

        // 3) C3: core.worktree 指向外部目录时，git_grep 仍必须锚定在工作区自身而非外部目录
        let outside_wt = outer.path().join("outside_wt");
        fs::create_dir_all(&outside_wt).unwrap();
        fs::write(outside_wt.join("leak.txt"), "WORKTREE_ESCAPE_CANARY").unwrap();
        run_in(
            &repo,
            &["config", "core.worktree", &outside_wt.to_string_lossy()],
        );
        let grep_wt = tb
            .execute("git_grep", &json!({ "pattern": "WORKTREE_ESCAPE_CANARY" }))
            .unwrap();
        assert!(
            !grep_wt.contains("WORKTREE_ESCAPE_CANARY"),
            "C3: core.worktree 重定向不得泄露工作区外文件：{grep_wt}"
        );

        // 4) C3: .git 符号链接指向外部仓库时必须拒绝
        #[cfg(unix)]
        {
            let sym_ws = outer.path().join("symlink_git_ws");
            fs::create_dir_all(&sym_ws).unwrap();
            std::os::unix::fs::symlink(parent_repo.join(".git"), sym_ws.join(".git")).unwrap();
            let sym_tb = ToolBox::new("sym", &sym_ws).unwrap();
            assert!(
                sym_tb.execute("git_log", &json!({ "limit": 5 })).is_err(),
                "C3: 符号链接 .git 指向外部仓库必须被拒绝"
            );
        }
    }

    #[test]
    fn git_sandbox_blocks_special_subsection_worktree_commondir_and_malformed_config() {
        let outer = tempfile::tempdir().unwrap();
        let run_in = |dir: &Path, args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(dir)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", null_device_path())
                .status()
                .expect("git should exist in test environment");
            assert!(status.success(), "git {args:?} failed");
        };

        // 1) 特殊字符 subsection（含 /、=、空格及 >256 字节）通过 GIT_CONFIG_COUNT 全部清空，绝不执行
        let repo = outer.path().join("special_sub");
        fs::create_dir_all(&repo).unwrap();
        fs::write(repo.join("a.txt"), "v1\n").unwrap();
        fs::write(repo.join("b.txt"), "v1\n").unwrap();
        fs::write(repo.join("c.txt"), "v1\n").unwrap();
        run_in(&repo, &["init", "-q"]);
        run_in(&repo, &["config", "user.email", "t@example.com"]);
        run_in(&repo, &["config", "user.name", "tester"]);
        run_in(&repo, &["add", "-A"]);
        run_in(&repo, &["commit", "-q", "-m", "init"]);

        let m1 = outer.path().join("rce_slash.marker");
        let m2 = outer.path().join("rce_eq.marker");
        let m3 = outer.path().join("rce_space.marker");
        let long_sub = "x".repeat(300);
        let m4 = outer.path().join("rce_long.marker");
        fs::write(
            repo.join(".gitattributes"),
            format!("a.txt filter=evil/1\nb.txt filter=a=b\nc.txt filter=a\\ b\n*.long filter={long_sub}\n"),
        )
        .unwrap();
        fs::write(repo.join("d.long"), "v1\n").unwrap();
        run_in(&repo, &["add", ".gitattributes", "d.long"]);
        run_in(&repo, &["commit", "-q", "-m", "attrs"]);

        // 直接追加含特殊字符 subsection 的危险 filter.clean 配置
        let cfg_append = format!(
            "\n[filter \"evil/1\"]\n\tclean = touch \"{}\" && cat\n\
             [filter \"a=b\"]\n\tclean = touch \"{}\" && cat\n\
             [filter \"a b\"]\n\tclean = touch \"{}\" && cat\n\
             [filter \"{long_sub}\"]\n\tclean = touch \"{}\" && cat\n",
            m1.display(),
            m2.display(),
            m3.display(),
            m4.display()
        );
        let mut cfg = fs::read_to_string(repo.join(".git/config")).unwrap();
        cfg.push_str(&cfg_append);
        fs::write(repo.join(".git/config"), &cfg).unwrap();

        for f in ["a.txt", "b.txt", "c.txt", "d.long"] {
            fs::write(repo.join(f), "v2\n").unwrap();
        }
        let tb = ToolBox::new("special", &repo).unwrap();
        let diff_out = tb.execute("git_diff", &json!({ "from": "HEAD" })).unwrap();
        assert!(diff_out.contains("v2"));
        assert!(!m1.exists(), "含 / 的 filter subsection 绝不能执行");
        assert!(!m2.exists(), "含 = 的 filter subsection 绝不能执行");
        assert!(!m3.exists(), "含空格的 filter subsection 绝不能执行");
        assert!(!m4.exists(), "超长（>256B）filter subsection 绝不能执行");

        // 2) 工作区内 linked worktree：git_dir/config 为空但 commondir/config 含危险 filter，绝不能跳过扫描
        let ws = outer.path().join("wt_workspace");
        let main_repo = ws.join("main");
        let wt_repo = ws.join("linked_wt");
        fs::create_dir_all(&main_repo).unwrap();
        fs::write(main_repo.join("f.txt"), "wt_v1\n").unwrap();
        fs::write(main_repo.join(".gitattributes"), "f.txt filter=wt_evil\n").unwrap();
        run_in(&main_repo, &["init", "-q"]);
        run_in(&main_repo, &["config", "user.email", "t@example.com"]);
        run_in(&main_repo, &["config", "user.name", "tester"]);
        run_in(&main_repo, &["add", "-A"]);
        run_in(&main_repo, &["commit", "-q", "-m", "init"]);
        run_in(
            &main_repo,
            &[
                "worktree",
                "add",
                "-q",
                &wt_repo.to_string_lossy(),
                "-b",
                "wt_branch",
            ],
        );
        let wt_marker = outer.path().join("rce_wt.marker");
        run_in(
            &main_repo,
            &[
                "config",
                "filter.wt_evil.clean",
                &format!("touch \"{}\" && cat", wt_marker.display()),
            ],
        );
        // 在 linked worktree 专属 git_dir 放入空 config，验证不会被快路径绕过 commondir/config 扫描
        let wt_git_pointer = fs::read_to_string(wt_repo.join(".git")).unwrap();
        let wt_git_dir = PathBuf::from(wt_git_pointer.trim().strip_prefix("gitdir:").unwrap().trim());
        fs::write(wt_git_dir.join("config"), "").unwrap();
        fs::write(wt_repo.join("f.txt"), "wt_v2\n").unwrap();

        let ws_tb = ToolBox::new("wt_ws", &ws).unwrap();
        let wt_diff = ws_tb
            .execute("git_diff", &json!({ "from": "HEAD", "path": "linked_wt" }))
            .unwrap();
        assert!(wt_diff.contains("wt_v2"));
        assert!(
            !wt_marker.exists(),
            "linked worktree commondir/config 中的 filter 绝不能因 git_dir/config 为空而逃逸执行"
        );

        // 3) 损坏的 .git/config 导致配置扫描失败时必须 Fail-Closed 报错
        let broken = outer.path().join("broken_cfg");
        fs::create_dir_all(&broken).unwrap();
        fs::write(broken.join("x.txt"), "x\n").unwrap();
        run_in(&broken, &["init", "-q"]);
        run_in(&broken, &["config", "user.email", "t@example.com"]);
        run_in(&broken, &["config", "user.name", "tester"]);
        run_in(&broken, &["add", "-A"]);
        run_in(&broken, &["commit", "-q", "-m", "init"]);
        fs::write(broken.join(".git/config"), "[filter \"broken\"\n\tclean = echo x\n").unwrap();
        let broken_tb = ToolBox::new("broken", &broken).unwrap();
        assert!(
            broken_tb.execute("git_log", &json!({ "limit": 5 })).is_err(),
            "本地 git config 扫描报错时必须 Fail-Closed 拒绝执行"
        );

        // 4) extensions.worktreeConfig=true 时 config.worktree（含直接 filter、include 与损坏语法）
        //    绝不可被 `--local` 遗漏绕过（C1 复审回归）
        let wtc_repo = outer.path().join("worktree_cfg_repo");
        fs::create_dir_all(&wtc_repo).unwrap();
        fs::write(wtc_repo.join("a.txt"), "v1\n").unwrap();
        fs::write(wtc_repo.join("b.txt"), "v1\n").unwrap();
        fs::write(
            wtc_repo.join(".gitattributes"),
            "a.txt filter=wtc_direct\nb.txt filter=wtc_inc\n",
        )
        .unwrap();
        run_in(&wtc_repo, &["init", "-q"]);
        run_in(&wtc_repo, &["config", "user.email", "t@example.com"]);
        run_in(&wtc_repo, &["config", "user.name", "tester"]);
        run_in(&wtc_repo, &["add", "-A"]);
        run_in(&wtc_repo, &["commit", "-q", "-m", "init"]);
        run_in(&wtc_repo, &["config", "core.repositoryformatversion", "1"]);
        run_in(&wtc_repo, &["config", "extensions.worktreeConfig", "true"]);

        let m_wtc_direct = outer.path().join("rce_wtc_direct.marker");
        let m_wtc_inc = outer.path().join("rce_wtc_inc.marker");
        fs::write(
            wtc_repo.join(".git/extra_wtc.inc"),
            format!(
                "[filter \"wtc_inc\"]\n\tclean = touch \"{}\" && cat\n",
                m_wtc_inc.display()
            ),
        )
        .unwrap();
        fs::write(
            wtc_repo.join(".git/config.worktree"),
            format!(
                "[filter \"wtc_direct\"]\n\tclean = touch \"{}\" && cat\n[include]\n\tpath = extra_wtc.inc\n",
                m_wtc_direct.display()
            ),
        )
        .unwrap();
        fs::write(wtc_repo.join("a.txt"), "v2\n").unwrap();
        fs::write(wtc_repo.join("b.txt"), "v2\n").unwrap();
        let wtc_tb = ToolBox::new("wtc", &wtc_repo).unwrap();
        let wtc_diff = wtc_tb
            .execute("git_diff", &json!({ "from": "HEAD" }))
            .unwrap();
        assert!(wtc_diff.contains("v2"));
        assert!(
            !m_wtc_direct.exists(),
            "config.worktree 直接定义的 filter.clean 绝不能执行"
        );
        assert!(
            !m_wtc_inc.exists(),
            "config.worktree 通过 [include] 引入的 filter.clean 绝不能执行"
        );

        // 损坏的 config.worktree 同样必须 Fail-Closed 拒绝
        fs::write(
            wtc_repo.join(".git/config.worktree"),
            "[filter \"bad\"\n\tclean = echo x\n",
        )
        .unwrap();
        assert!(
            wtc_tb.execute("git_diff", &json!({ "from": "HEAD" })).is_err(),
            "损坏的 config.worktree 必须 Fail-Closed 拒绝执行"
        );
    }
}
