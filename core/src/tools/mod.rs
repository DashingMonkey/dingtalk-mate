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
        tools.push(json!({
            "type": "function",
            "function": {
                "name": "expand_projects",
                "description": "仅当问题明显属于另一个独立业务项目、而非当前项目时才调用：请求开放全量项目库继续只读检索。若只是第三方依赖包或商业版框架封装源码不在本地仓库，不要调用此工具。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "reason": { "type": "string", "description": "为什么判断问题属于另一个业务项目而非当前项目" }
                    }
                }
            }
        }));
    }
    tools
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
                && SKIP_DIRS.contains(&name.as_ref())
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
        if sql_only {
            if is_sql_candidate_rel(&rel) {
                out.push(path);
            }
        } else if !is_noisy_search_file(&rel) {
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
    stdout: String,
    stderr: String,
}

fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = pipe {
            let _ = (&mut p).take(MAX_GIT_PIPE_BYTES).read_to_end(&mut buf);
            // 读完上限后丢弃剩余管道数据，避免子进程阻塞在写管道，同时杜绝大 diff 爆内存
            let _ = std::io::copy(&mut p, &mut std::io::sink());
        }
        buf
    })
}

fn run_git(
    root: &Path,
    args: &[String],
    timeout: Duration,
    budget: ToolBudget<'_>,
) -> Result<GitOutput> {
    budget.check()?;
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(root)
        .arg("--no-pager")
        .arg("-c")
        .arg("core.quotepath=false")
        .arg("-c")
        .arg("core.fsmonitor=false")
        .arg("-c")
        .arg("core.hooksPath=/dev/null")
        .arg("-c")
        .arg("diff.external=")
        .arg("-c")
        .arg("credential.helper=")
        .arg("-c")
        .arg("filter.lfs.smudge=")
        .arg("-c")
        .arg("filter.lfs.process=")
        .arg("-c")
        .arg("protocol.ext.allow=never")
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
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
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out_handle.join();
                    let _ = err_handle.join();
                    return Err(e);
                }
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out_handle.join();
                    let _ = err_handle.join();
                    return Err(CoreError::msg("git 命令执行超时"));
                }
                thread::sleep(Duration::from_millis(30));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_handle.join();
                let _ = err_handle.join();
                return Err(CoreError::msg(format!("等待 git 结束失败：{e}")));
            }
        }
    };
    let stdout = String::from_utf8_lossy(&out_handle.join().unwrap_or_default()).to_string();
    let stderr = String::from_utf8_lossy(&err_handle.join().unwrap_or_default()).to_string();
    Ok(GitOutput {
        success: status.success(),
        stdout,
        stderr,
    })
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
    if norm.split('/').any(|part| part == "..") {
        return Err(CoreError::msg("路径不能包含 .."));
    }
    reject_hidden_path(&norm)?;
    Ok(Some(norm))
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
    root: PathBuf,
}

impl ToolBox {
    pub fn new(name: impl Into<String>, project_root: &Path) -> Result<Self> {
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
            if is_dir && SKIP_DIRS.contains(&name.as_str()) {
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
            if is_dir && SKIP_DIRS.contains(&name.as_str()) {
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
                    let is_safe_sub_git = fs::symlink_metadata(&sub_path)
                        .map(|m| m.is_dir() && !m.file_type().is_symlink())
                        .unwrap_or(false)
                        && sub_path.join(".git").exists();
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
        // 自动预载根目录 AGENTS.md / CLAUDE.md（参考 Codex CLI / OpenCode），严格走 resolve_in_root 防符号链接逃逸
        for doc_name in ["AGENTS.md", "CLAUDE.md"] {
            if let Ok(doc_path) = resolve_in_root(&self.root, doc_name) {
                if let Ok(meta) = fs::metadata(&doc_path) {
                    if meta.is_file() && meta.len() > 0 && meta.len() <= 200_000 {
                        if let Ok(raw) = fs::read_to_string(&doc_path) {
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
        out
    }

    /// 校验子目录路径在 `self.root` 内且非符号链接逃逸/隐藏目录，安全作为 git 仓库根。
    fn safe_sub_repo_root(&self, candidate: &Path) -> Option<PathBuf> {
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
        let git_entry = canon.join(".git");
        if !git_entry.exists() {
            return None;
        }
        Some(canon)
    }

    /// 发现工作区下直接子目录中的独立 git 仓库（最多返回 4 个，并返回总仓库数以便提示省略）。
    fn discover_sub_git_repos(&self) -> (Vec<(String, PathBuf)>, usize) {
        let Ok(entries) = fs::read_dir(&self.root) else {
            return (Vec::new(), 0);
        };
        let mut dirs: Vec<(String, PathBuf)> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                if name.starts_with('.') || SKIP_DIRS.contains(&name.as_str()) {
                    return None;
                }
                let p = e.path();
                let canon = self.safe_sub_repo_root(&p)?;
                Some((name, canon))
            })
            .collect();
        dirs.sort_by(|a, b| a.0.cmp(&b.0));
        let total = dirs.len();
        (dirs.into_iter().take(4).collect(), total)
    }

    /// 解析 git 操作应使用的仓库根与相对路径。
    fn resolve_git_target(&self, rel_path: Option<String>) -> Result<(PathBuf, Option<String>)> {
        if self.root.join(".git").exists() {
            return Ok((self.root.clone(), rel_path));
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
                if let Some(canon) = self.safe_sub_repo_root(&probe) {
                    let rest = parts[idx + 1..].join("/");
                    let sub_rel = if rest.is_empty() { None } else { Some(rest) };
                    return Ok((canon, sub_rel));
                }
            }
        }
        let (sub_repos, total_repos) = self.discover_sub_git_repos();
        if sub_repos.len() == 1 && total_repos == 1 {
            return Ok((sub_repos[0].1.clone(), rel_path));
        }
        if !sub_repos.is_empty() {
            let names = sub_repos
                .iter()
                .map(|(n, _)| n.as_str())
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
        Ok((self.root.clone(), rel_path))
    }

    fn read_file(&self, args: &Value, budget: ToolBudget<'_>) -> Result<String> {
        let path = resolve_in_root(&self.root, &arg_str(args, "path"))?;
        let meta = fs::metadata(&path)?;
        if !meta.is_file() {
            return Err(CoreError::msg("不是文件"));
        }
        if meta.len() > MAX_LARGE_FILE_READ_BYTES {
            return Err(CoreError::msg(format!(
                "文件超过上限（{} 字节，最大支持 50 MiB）",
                meta.len()
            )));
        }
        let mut file = fs::File::open(&path)?;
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

    fn git_branches_for_repo(repo_root: &Path, budget: ToolBudget<'_>) -> Result<String> {
        let res = run_git(
            repo_root,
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
        if !self.root.join(".git").exists() && path.is_none() {
            let (sub_repos, total_repos) = self.discover_sub_git_repos();
            if sub_repos.len() > 1 {
                let mut sections = Vec::new();
                let mut any_ok = false;
                let mut last_err: Option<CoreError> = None;
                for (name, repo_root) in &sub_repos {
                    budget.check()?;
                    match Self::git_branches_for_repo(repo_root, budget) {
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
        let (repo_root, _) = self.resolve_git_target(path)?;
        Self::git_branches_for_repo(&repo_root, budget)
    }

    fn git_show(&self, args: &Value, budget: ToolBudget<'_>) -> Result<String> {
        let rev = validate_ref(&arg_str(args, "ref"))?;
        let raw_path = validate_rel_path(&arg_str(args, "path"))?;
        let (repo_root, path) = self.resolve_git_target(raw_path)?;
        let res = match &path {
            Some(p) => run_git(
                &repo_root,
                &["show".into(), format!("{rev}:{p}")],
                GIT_TIMEOUT,
                budget,
            )?,
            None => run_git(
                &repo_root,
                &["ls-tree".into(), "-r".into(), "--name-only".into(), rev],
                GIT_TIMEOUT,
                budget,
            )?,
        };
        if !res.success {
            return Err(CoreError::msg(format!(
                "git 读取失败：{}",
                tail(&res.stderr, 300)
            )));
        }
        if path.is_none() {
            let visible: Vec<&str> = res
                .stdout
                .lines()
                .filter(|line| {
                    !line
                        .split('/')
                        .any(|seg| seg.starts_with('.') && seg != "." && seg != "..")
                })
                .collect();
            return Ok(truncate_chars(&visible.join("\n"), MAX_TOOL_OUTPUT_CHARS));
        }
        Ok(truncate_chars(&res.stdout, MAX_TOOL_OUTPUT_CHARS))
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

        let run_one = |repo_root: &Path, sub_path: Option<String>| -> Result<Option<String>> {
            let mut cmd_args: Vec<String> = vec![
                "grep".into(),
                "-n".into(),
                "-I".into(),
                "-E".into(),
                "--full-name".into(),
                "-e".into(),
                pattern.clone(),
            ];
            if let Some(ref r) = validated_ref {
                cmd_args.push(r.clone());
            }
            push_visible_pathspec(&mut cmd_args, sub_path);
            let res = run_git(repo_root, &cmd_args, Duration::from_secs(25), budget)?;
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

        if !self.root.join(".git").exists() && raw_path.is_none() {
            let (sub_repos, total_repos) = self.discover_sub_git_repos();
            if sub_repos.len() > 1 {
                let mut sections = Vec::new();
                let mut any_ok = false;
                let mut last_err: Option<CoreError> = None;
                for (name, repo_root) in &sub_repos {
                    budget.check()?;
                    match run_one(repo_root, None) {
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
        let (repo_root, sub_path) = self.resolve_git_target(raw_path)?;
        match run_one(&repo_root, sub_path)? {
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

        let run_one = |repo_root: &Path, sub_path: Option<String>| -> Result<String> {
            let mut cmd_args: Vec<String> = vec![
                "log".into(),
                "--oneline".into(),
                "--decorate=short".into(),
                "-n".into(),
                limit.to_string(),
            ];
            if let Some(ref r) = validated_ref {
                cmd_args.push(r.clone());
            }
            push_visible_pathspec(&mut cmd_args, sub_path);
            let res = run_git(repo_root, &cmd_args, GIT_TIMEOUT, budget)?;
            if !res.success {
                return Err(CoreError::msg(format!(
                    "git log 失败：{}",
                    tail(&res.stderr, 300)
                )));
            }
            Ok(res.stdout)
        };

        if !self.root.join(".git").exists() && raw_path.is_none() {
            let (sub_repos, total_repos) = self.discover_sub_git_repos();
            if sub_repos.len() > 1 {
                let mut sections = Vec::new();
                let mut any_ok = false;
                let mut last_err: Option<CoreError> = None;
                for (name, repo_root) in &sub_repos {
                    budget.check()?;
                    match run_one(repo_root, None) {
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
        let (repo_root, sub_path) = self.resolve_git_target(raw_path)?;
        Ok(truncate_chars(&run_one(&repo_root, sub_path)?, MAX_TOOL_OUTPUT_CHARS))
    }

    fn git_diff(&self, args: &Value, budget: ToolBudget<'_>) -> Result<String> {
        let from = validate_ref(&arg_str(args, "from"))?;
        let to_raw = arg_str(args, "to");
        let raw_path = validate_rel_path(&arg_str(args, "path"))?;
        let (repo_root, sub_path) = self.resolve_git_target(raw_path)?;
        let mut cmd_args: Vec<String> = vec![
            "diff".into(),
            "--no-color".into(),
            "--no-ext-diff".into(),
            "--no-textconv".into(),
        ];
        if arg_bool(args, "stat_only", false) {
            cmd_args.push("--stat".into());
        }
        if to_raw.is_empty() {
            cmd_args.push(from);
        } else {
            let to = validate_ref(&to_raw)?;
            cmd_args.push(format!("{from}...{to}"));
        }
        push_visible_pathspec(&mut cmd_args, sub_path);
        let res = run_git(&repo_root, &cmd_args, Duration::from_secs(25), budget)?;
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
    pub fn from_projects(projects: &[Project], fallback_path: &str) -> Result<Self> {
        let mut boxes = Vec::new();
        let mut skipped_warnings = Vec::new();
        for p in projects {
            match ToolBox::new(p.name.clone(), Path::new(&p.path)) {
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
        let wanted = arg_str(args, "project");
        let tb = if wanted.is_empty() {
            &self.boxes[0]
        } else {
            let exact = self
                .boxes
                .iter()
                .find(|b| b.name.eq_ignore_ascii_case(&wanted));
            let found = if let Some(b) = exact {
                Ok(b)
            } else {
                let wanted_lower = wanted.to_lowercase();
                let matches: Vec<&ToolBox> = self
                    .boxes
                    .iter()
                    .filter(|b| b.name.to_lowercase().contains(&wanted_lower))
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
}
