<p align="center">
  <img src="src-tauri/icons/icon.png" alt="DingTalkMate" width="96" height="96" />
</p>

<h1 align="center">DingTalkMate（钉钉搭子）</h1>

<p align="center"><strong>被 @ 之后，先让 AI 在本地项目里查资料分析再回复</strong></p>

<p align="center">
  面向 Windows 与 macOS 的钉钉只读监听与 AI 分析应答台。<br />
  本机只读解密钉钉消息，自动分诊路由到对应项目库，<br />
  用只读工具查代码、文档与 SQL 后再起草回复，由你确认、复制、发送。
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-3b9b69?style=flat-square" alt="MIT 许可证" /></a>
  <img src="https://img.shields.io/badge/platform-macOS%20%7C%20Windows-4b5563?style=flat-square" alt="macOS 与 Windows" />
  <img src="https://img.shields.io/badge/Tauri%20v2-Rust%20%2B%20React-24c8db?style=flat-square" alt="Tauri v2" />
</p>

<p align="center">
  <a href="#快速开始">快速开始</a> ·
  <a href="#核心功能">核心功能</a> ·
  <a href="#工程结构">工程结构</a> ·
  <a href="#安全与隐私">安全与隐私</a> ·
  <a href="#开发">开发</a>
</p>

DingTalkMate（钉钉搭子）是一个本地桌面研发应答工作台。它不建钉钉机器人、不接开放平台、不依赖公网回调，而是直接只读拷贝并解密本机钉钉桌面端的 SQLite 数据库，监听群聊 `@我` 与单聊消息；命中后先做轻量 AI 分诊（过滤寒暄、归并追问、识别意图与项目），再让模型通过 `list_dir`、`read_file`、`search_code`、`search_sql` 与只读 `git` 工具在本地项目里自行检索代码、Markdown/TXT 文档、SQL 与配置等资料并分析，输出带 `文件:行号` 依据的定位结论与建议回复。

整个链路严格**只读**且**人工在环**：不写回钉钉数据库、绝不自动发送消息；代码工具限制在项目目录内，不修改文件也不切换分支（跨分支查证通过只读 `git` 子命令完成）。详细设计见 [`docs/DESIGN.md`](docs/DESIGN.md)。

## 快速开始

环境要求：Node.js ≥ 22.12、Rust 1.90+（edition 2024）、系统 `git`（供只读分支/差异工具调用），以及已登录的本机钉钉桌面端。

```sh
npm install
npm run dev
```

`dev` 在 Tauri v2 原生壳中启动 Vite 热更新：修改 `src/` 即时生效，修改 `core/` 或 `src-tauri/` 会自动重新编译重启。如果只想在浏览器里用内存示例数据预览界面，可运行 `npm run dev:web`。

```sh
npm run build:exe   # 类型检查 + 仅产出可执行文件（跳过安装包）
npm run build       # 类型检查 + 完整打包（Windows NSIS 安装包）
```

Windows 下可直接运行 `build.bat` 一键关闭旧进程、检查依赖、编译并启动（`build.bat nobundle` 跳过安装包）；macOS 下可直接双击或执行 `启动DingTalkMate.command`。

### 平台说明

- **Windows（主力支持）**：完整支持自动发现 `%APPDATA%/DingTalk` 账号目录、NSIS 安装包构建、系统托盘驻留，以及 DPAPI 封装本地凭据库主密钥。
- **macOS（源码构建）**：支持从源码运行与构建，自动扫描 `DingTalkMac`（含沙盒容器）账号目录；凭据库主密钥以 `0600` 权限存放。

### 首次使用

1. **连接数据源**：启动后进入「AI 引擎与设置 → 钉钉数据源」，确认状态为已连接（默认自动发现 `*_v3` / `*_v2` 目录并从日志解析真实 UID，也可手动指定）。首次启动以当前时间为监听起点，不会倒灌历史消息。
2. **配置模型**：在「AI 引擎与设置」选择厂商预设（DeepSeek、智谱 GLM、通义千问、火山引擎、Gemini、OpenAI、Ollama 等）或自定义兼容地址，支持一键拉取 `/models` 与「测试连接」。暂不配模型也可开启「演示模式」或载入演示数据体验完整流程。
3. **建立项目与会话关联**：在「项目资产库」登记本地仓库（名称、别名、目录、备注），在「会话关联」配置群聊/单聊与项目的多对多映射，并可按会话附加专属提示词（如指定分支或客户环境）。
4. **审阅与回复**：收到命中消息后，任务自动流转至「待审阅」；核对定位报告、工具调用轨迹与可选 SQL 卡片，编辑并一键复制回复草稿粘贴到钉钉发送即可。

## 核心功能

- **本地只读钉钉监听**：自动发现本机钉钉 v3 / v2 数据库，采用 AES-128-ECB 页解密与 WAL 校验和重建读取临时快照，同步后自动清理快照文件，不写回原库、无需机器人或开放平台权限。
- **两阶段 AI 分诊与归并（Triage）**：自动过滤「收到 / 好的 / 谢谢」等纯寒暄确认消息；将同一会话或发送人的后续追问自动归并到进行中任务的时间线；自动识别 `bug`（Bug 排查）、`field`（业务答疑：字段口径、流程规则、文档说明等）、`feasibility`（需求评估）、`sql`（SQL 查询/生成）、`general`（其他）等意图。
- **项目资产库与多对多路由**：项目与会话（群聊 / 单聊）解耦管理，支持一个会话关联多个项目，以及会话级专属提示词（生成待办时快照保存）；关联未命中时，可按设置回退到全量项目库做兜底路由。
- **多项目只读分析工具箱**：内置 `list_dir`、`read_file`、`search_code`、`search_sql`（专注 `.sql`、MyBatis Mapper `.xml`、DAO / Repository / Schema）及 `git_branches`、`git_show`、`git_grep`、`git_log`、`git_diff`，可检索代码、Markdown/TXT 文档与配置等文本资料，跨仓库按需检索、禁止路径越界与非法 ref，并在界面完整展示工具调用轨迹（Tool Trace）。
- **多厂商模型与思考强度适配**：内置 DeepSeek、智谱 GLM、DashScope、火山引擎、Gemini、OpenAI、Ollama 及任意 Chat Completions 兼容接口；自动适配各厂商思考模式参数（`thinking` / `enable_thinking` / `reasoning_effort`）与 `max_completion_tokens`，支持 429/5xx 退避重试、拉取远端模型列表与连通性测试。
- **人工在环应答台**：按 `## 定位结论`、`## SQL 语句`（可选）与 `## 建议回复` 结构化展示；支持任务状态机（`pending → detecting → reviewing → done / voided / ignored`）、按 `cid:mid` 去重、草稿编辑、一键复制与重检，绝不自动替你发消息。
- **本地加密凭据库**：API Key 以 AES-256-GCM 加密保存在应用数据目录的 `secrets/` 中，明文在内存释放时通过 `zeroize` 清零。Windows 下主密钥 `vault.key` 额外使用系统 DPAPI（`CryptProtectData`）封装；macOS/Linux 下以 `0600` 权限落盘。Key 不会写入设置文件，也不回传渲染进程。
- **托盘常驻与工作台主题**：支持单实例运行、关闭窗口最小化到系统托盘后台持续监听；提供浅色 / 深色 / 跟随系统主题与 4 种强调色（Jade / Amber / Slate / Rose），以及无网络依赖的本地演示模式。
- **检查更新**：应用内「设置 → 外观与托盘」可一键检查 GitHub Releases 新版本，发现更新时通知里直接提供「打开下载页」（发布源配置见 `shared/release.json`）。

## 工程结构

| 路径 | 职责 |
| --- | --- |
| `src/` | React 工作台（任务应答台、项目资产库、会话关联、AI 引擎与设置）、主题与内存 Mock 预览 |
| `shared/` | 前端类型契约（`api.ts`）、RPC 方法白名单（`methods.ts`，与后端静态对齐）与检查更新发布源（`release.json`） |
| `src-tauri/` | Tauri v2 原生窗口壳、单实例与系统托盘、白名单 RPC（`rpc.rs`）、后台轮询与分析 Worker（`worker.rs`） |
| `core/src/dingtalk/` | 账号发现与日志 UID 解析（`account.rs`）、AES-ECB 页解密与 WAL 重建（`crypto.rs`）、只读快照解析（`snapshot.rs`） |
| `core/src/builtin.rs` | 两阶段内置 AI 引擎：多厂商 Chat Completions 适配、Triage 分诊归并、多项目只读文件/SQL/Git 工具箱 |
| `core/src/store.rs`、`ingest.rs` | 应用 SQLite 持久化（设置、项目、关联、会话缓存、待办与时间线）及消息入队去重 |
| `core/src/secrets.rs`、`service.rs` | AES-256-GCM + DPAPI 本地凭据库，以及面向 RPC 的用例编排 |
| `core/tests/`、`core/examples/` | 合成加密钉钉库端到端测试（`e2e.rs`）与本机真实钉钉库只读诊断示例（`scan.rs`） |
| `docs/DESIGN.md` | 详细设计文档（数据格式、状态机、RPC、UI 规范与测试策略） |

## 安全与隐私

- **本地数据隔离**：消息、待办、报告与凭据库仅保存在本机应用数据目录（Windows 默认 `%APPDATA%/app.dingtalkmate.desktop`，可通过环境变量 `DINGTALKMATE_DATA_DIR` 覆盖）；钉钉临时快照在同步后自动清理。
- **只读与沙箱边界**：钉钉数据库仅只读拷贝解密，不写回、不回传；只读工具校验规范化路径防止目录穿越，`git` 仅开放只读子命令并校验 ref 与相对路径；应用不提供自动发送功能。
- **凭据防护范围**：本地信封加密防护误拷、云备份与设置文件泄露，不隔离同一系统用户下的其他进程。
- **模型外传边界**：使用云端模型时，分诊阶段会发送当前会话近 1 小时内最多 60 条非系统/非机器人聊天上下文（含群内未 `@我` 的成员发言，用于理解指代与归并），分析阶段会发送命中的消息/附图及已授权项目目录内的相关代码/文档片段；对资料外传敏感的场景请使用本机 Ollama（`http://127.0.0.1:11434/v1`）或内网兼容网关，并在符合公司数据安全规范的前提下使用。

## 开发

```sh
npm run typecheck                                # TypeScript 类型检查
npm run format:check                             # Prettier 格式检查
cargo test --workspace                           # Rust 单测与合成加密库端到端测试
cargo run -p dingtalk-mate-core --example scan   # 本机真实钉钉数据只读诊断
```

RPC 方法白名单由 `shared/methods.ts` 与 `src-tauri/src/rpc.rs` 对齐，后端状态变更通过 `dingtalkmate://changed` 事件推送前端刷新。

## 许可证

基于 [MIT 许可证](LICENSE) 开源。
