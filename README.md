<p align="center">
  <img src="src-tauri/icons/icon.png" alt="DingTalkMate" width="96" height="96" />
</p>

<h1 align="center">DingTalkMate（钉钉搭子）</h1>

<p align="center">
  <strong>无需开通官方 CLI，直读本机钉钉库 · 被 @ 后先让 AI 检索项目工作空间，再起草回复</strong>
</p>

<p align="center">
  面向 Windows 与 macOS 的本地只读钉钉监听与 AI 分析应答台。<br />
  <strong>免企业管理员审批 · 免官方 CLI / 机器人 / 开放平台配置</strong>，直接只读解析本机钉钉数据库，<br />
  自动分诊并只读检索工作空间内的<strong>代码、文档、SQL、配置与 Git 历史</strong>，生成有据可查的回复草稿，确认后再发送。
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-3b9b69?style=flat-square" alt="MIT 许可证" /></a>
  <img src="https://img.shields.io/badge/直读本机钉钉库-免官方%20CLI%20%7C%20免机器人-0ea5e9?style=flat-square" alt="免官方 CLI 与机器人" />
  <img src="https://img.shields.io/badge/只读检索-工作空间全量文本资料-6366f1?style=flat-square" alt="只读检索工作空间全量文本资料" />
  <img src="https://img.shields.io/badge/platform-Windows%20%7C%20macOS-4b5563?style=flat-square" alt="Windows 与 macOS" />
  <img src="https://img.shields.io/badge/Tauri%20v2-Rust%20%2B%20React-24c8db?style=flat-square" alt="Tauri v2" />
</p>

<p align="center">
  <a href="#工作流程">工作流程</a> ·
  <a href="#为什么直读本机库">为什么直读本机库</a> ·
  <a href="#不止查代码检索整个项目工作空间">全工作空间检索</a> ·
  <a href="#核心能力">核心能力</a> ·
  <a href="#快速开始">快速开始</a> ·
  <a href="#安全与隐私">安全与隐私</a> ·
  <a href="#工程结构与开发">开发</a>
</p>

---

在日常研发与项目交付中，实施、测试或同事经常在钉钉群里 `@你` 或私聊追问报错原因、字段口径、需求可行性或查询 SQL。传统做法往往要手动翻仓库、找文档、切分支再组织语言回复。

**DingTalkMate（钉钉搭子）** 把这一整套动作自动化到了本地桌面端：它**不开通钉钉官方 CLI、不申请开放平台、不建机器人**，直接只读解密你本机钉钉桌面端的 SQLite 数据库；收到消息后先由轻量 AI 分诊去噪与路由，再让 AI 只读检索对应**项目工作空间内的各类文件**，输出带 `文件:行号` 依据的定位结论与口语化建议回复，由你人工确认、一键复制后粘贴发送。

> 全链路严格**只读**且**人工在环**：绝不写回钉钉原库、绝不修改本地文件或切换分支、绝不自动发送消息。详细架构见 [`docs/DESIGN.md`](docs/DESIGN.md)。

## 工作流程

```mermaid
flowchart LR
    A["本机钉钉消息 (群聊 @我 / 单聊 / 附图)"] --> B["本地只读解密 (SQLite + WAL)"]
    B --> C["AI 轻量分诊 (滤寒暄 · 并追问 · 路由)"]
    C --> D["工作空间只读检索 (代码 · 文档 · SQL · 配置 · Git)"]
    D --> E["人工审阅应答台 (核对依据 · 一键复制)"]
```

## 为什么直读本机库

普通研发人员在企业环境里通常没有管理员权限，很难走通**钉钉官方 CLI / 开放平台**审批，也没法把机器人拉进每一个客户群和实施支持群。DingTalkMate 直接复用本机已登录的钉钉桌面端数据：

| 对比维度 | 钉钉官方 CLI / 开放平台 / 机器人 | DingTalkMate（直读本机钉钉库） |
| --- | --- | --- |
| **开通门槛** | 需开通官方 CLI 或开放平台应用、管理员审批、申请接口权限 | **零审批、零配置**，本机已登录钉钉桌面端即可自动识别 |
| **消息覆盖** | 机器人仅限拉入的群，单聊、客户群、外部群常受限 | **覆盖本机可见的全部群聊 `@我` 与单聊**（含截图与引用回复） |
| **部署依赖** | 常依赖公网回调地址、事件订阅或企业开放接口 | **纯本地只读拷贝解密 SQLite + WAL**，同步后自动清理临时快照 |
| **安全边界** | 机器人自动回复存在答错或越权发言风险 | **严格只读 + 人工在环**，仅生成报告与草稿，确认后再手动发送 |

## 不止查代码：检索整个项目工作空间

DingTalkMate 的「项目资产库」并不要求目录必须是代码仓库——任何包含项目资料的本地文件夹都可以作为工作空间登记。AI 通过内置只读工具箱，可以浏览目录并检索工作空间内的**全部非隐藏文本文件**（源码、Markdown / TXT 文档、需求与设计说明、接口文档、YAML / JSON / XML 配置、SQL 脚本、变更记录、运维排障手册等，自动跳过二进制文件与 `.env` / `.git` 等隐藏文件）；若目录本身是 Git 仓库，还可跨分支只读检索历史与差异。

| 典型提问场景 | AI 在工作空间里查什么 | 输出结果 |
| --- | --- | --- |
| **线上报错 / Bug 排查** | 检索前后端源码、异常日志配置、`git log` / 跨分支 `git diff` | 根因分析、`文件:行号` 依据、规避或修复建议与回复草稿 |
| **业务规则 / 字段口径答疑** | 联动检索需求文档、设计文档、接口说明、前端页面与后端逻辑 | 清晰口径说明、资料章节或代码位置依据与简短口语回复 |
| **取数 / SQL 提取与生成** | 优先检索 `.sql`、MyBatis Mapper `.xml`、实体与表结构定义 | 自动展开动态条件，附带可一键复制的 **SQL 卡片** |
| **需求评估 / 运维排障** | 查阅部署文档、配置文件、排障手册与多仓库关联代码 | 改动范围、是否改表、大致工作量与风险点评估 |

## 核心能力

- **免官方 CLI，直读本机钉钉库**：自动发现本机钉钉 v3 / v2 数据库，通过 AES-128-ECB 页解密与 WAL 校验和重建读取临时快照，同步后及启动时自动清理明文快照，绝不写回原库。
- **两阶段 AI 分诊与追问归并**：自动过滤「收到 / 好的 / 谢谢」等纯寒暄与终态收尾客套；将同一会话的连续追问、引用回复与我方发起前文自动合批归并；支持多模态理解消息中的截图/图片。
- **多工作空间资产库与多对多路由**：工作空间与钉钉群聊/单聊解耦管理，支持一个会话关联多个工作空间（如前端仓库 + 后端仓库 + 文档目录），支持会话级专属提示词（如指定排查分支或客户环境），并可按需开关「全量项目库兜底路由」。
- **跨工作空间只读工具箱与调用轨迹**：内置 `list_dir`、`read_file`、`search_code`、`search_sql` 及只读 `git` 子命令（`git_branches` / `git_show` / `git_grep` / `git_log` / `git_diff`），全程在界面展示工具调用轨迹（Tool Trace），每条结论均可追溯。
- **多厂商模型与思考强度适配**：内置 DeepSeek、智谱 GLM、阿里云百炼（Qwen）、火山方舟（豆包）、Gemini、OpenAI、Ollama 及任意 OpenAI Chat Completions 兼容接口；自动适配思考模式参数与 `max_completion_tokens`，支持一键拉取 `/models`、连通性测试与 429/5xx 退避重试。
- **人工在环应答台**：按 `## 定位结论`、`## SQL 语句`（可选）与 `## 建议回复` 结构化呈现；支持任务状态机（`pending → detecting → reviewing → done / voided / ignored`）、草稿编辑自动保存、一键复制与重新分析。
- **本地加密凭据库与托盘常驻**：API Key 使用 AES-256-GCM 加密存放，Windows 下主密钥额外以 DPAPI 封装、macOS/Linux 下以 `0600` 权限落盘，主密钥在内存释放时通过 `zeroize` 清零；支持单实例托盘常驻、浅/深色与 4 种强调色主题，以及应用内检查 GitHub Releases 更新。

## 快速开始

### 环境要求

- Node.js ≥ 22.12、Rust 1.90+（edition 2024）
- 系统已安装 `git`（用于只读跨分支/历史工具；纯文档目录工作空间不依赖 git）
- 本机已登录钉钉桌面端

### 本地运行与构建

```sh
npm install
npm run dev         # 启动 Tauri v2 桌面端 + Vite 热更新
```

- 仅在浏览器里用内存 Mock 数据预览界面：`npm run dev:web`
- 产出可执行文件（跳过安装包）：`npm run build:exe`
- 完整构建打包（Windows NSIS 安装包 / macOS `.app`）：`npm run build`

### 平台支持

- **Windows（主力支持）**：完整支持自动发现 `%APPDATA%/DingTalk` 账号目录、NSIS 安装包构建、系统托盘驻留，以及 DPAPI 封装本地凭据库主密钥。
- **macOS（源码构建）**：支持从源码运行与构建，自动扫描 `DingTalkMac`（含沙盒容器）账号目录；凭据库主密钥以 `0600` 权限存放。

### 首次使用

1. **确认数据源**：打开「AI 引擎与设置 → 钉钉数据源」，自动发现本机 `*_v3` / `*_v2` 账号目录并解析真实 UID（也可手动指定）。首次启动或恢复监听时最多回补最近 1 小时内的消息，不倒灌更早的历史记录。
2. **配置模型**：在「AI 引擎与设置」选择服务商预设或填入自定义兼容地址（也支持本机 Ollama / 内网网关），测试连接并保存。
3. **登记工作空间与关联**：在「项目资产库」添加本地工作空间目录（名称、别名、路径、备注），在「会话关联」建立群聊/单聊与工作空间的多对多映射。
4. **审阅并回复**：收到命中消息后，在任务应答台核对定位报告、工具调用轨迹与可选 SQL 卡片，微调并一键复制建议回复粘贴到钉钉发送即可。

## 安全与隐私

- **本地数据隔离**：消息、待办、报告与凭据库仅保存在本机应用数据目录（Windows 默认 `%APPDATA%/app.dingtalkmate.desktop`，可通过 `DINGTALKMATE_DATA_DIR` 覆盖）；解密快照在同步结束后及应用启动时自动清理。
- **严格只读与目录沙箱**：钉钉库仅只读拷贝解密，绝不写回；工作空间工具校验规范化路径防止目录穿越与符号链接越权，默认隔离 `.env` / `.git` 等隐藏文件与目录；`git` 仅开放只读子命令、禁用外部 diff/textconv 并校验 ref 与 pathspec；应用无自动发送能力。
- **凭据防护范围**：本地信封加密（AES-256-GCM + DPAPI / `0600`）防止误拷、云备份与设置文件泄露，且解封失败时不会静默覆写原密钥；注：本地加密不隔离同一系统用户下的其他进程。
- **模型外传边界**：使用云端模型时，分诊阶段会发送当前会话近 1 小时内最多 40 条非系统/非机器人聊天上下文（含群内未 `@我` 的成员发言，用于理解指代与归并），分析阶段会发送命中的消息/附图及已授权工作空间内的相关文本片段；对资料外传敏感的场景请使用本机 Ollama（`http://127.0.0.1:11434/v1`）或内网兼容网关，并在符合公司数据安全规范的前提下使用。

## 工程结构与开发

| 路径 | 职责 |
| --- | --- |
| `src/` | React 工作台（任务应答台、项目资产库、会话关联、AI 引擎与设置）、主题与内存 Mock 预览 |
| `shared/` | 前端类型契约（`api.ts`）、RPC 方法白名单（`methods.ts`）与检查更新发布源（`release.json`） |
| `src-tauri/` | Tauri v2 原生窗口壳、单实例与系统托盘、白名单 RPC（`rpc.rs`）、后台轮询与分析 Worker（`worker.rs`） |
| `core/src/dingtalk/` | 账号发现与日志 UID 解析（`account.rs`）、AES-ECB 页解密与 WAL 重建（`crypto.rs`）、只读快照解析（`snapshot.rs`） |
| `core/src/builtin.rs` | 两阶段内置 AI 引擎：多厂商 Chat Completions 适配、Triage 分诊归并、多工作空间只读文件/SQL/Git 工具箱 |
| `core/src/store.rs`、`ingest.rs` | 应用 SQLite 持久化（设置、工作空间、关联、会话缓存、待办与时间线）及消息合批去重 |
| `core/src/secrets.rs`、`service.rs` | AES-256-GCM + DPAPI 本地凭据库，以及面向 RPC 的用例编排 |
| `core/tests/`、`core/examples/` | 合成加密钉钉库端到端测试（`e2e.rs`）与本机真实钉钉库只读诊断示例（`scan.rs`） |

```sh
npm run typecheck                                # TypeScript 类型检查
npm run format:check                             # Prettier 格式检查
cargo test --workspace                           # Rust 单测与合成加密库端到端测试
cargo run -p dingtalk-mate-core --example scan   # 本机真实钉钉数据只读诊断
```

## 许可证

基于 [MIT 许可证](LICENSE) 开源。
