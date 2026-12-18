# DingTalkMate（钉钉搭子）详细设计

> 被 @ 之后的代码定位工作台。监听本机钉钉里「有人 @ 我 / 私聊我」的消息，按预先配置的项目映射生成待办，调用本地 DSH 在对应仓库里只读定位问题并起草回复；人看一眼、复制、粘贴发送，待办完成。

- 版本：v0.2.0（内置只读模型引擎 + 规则专属提示词）
- 平台：Windows 优先（macOS 可构建）
- 架构与视觉参考：`collate`（Tauri v2 + Rust core + React/TypeScript + Vite + SQLite + Alabaster / Obsidian 主题）

---

## 1. 背景与目标

### 1.1 场景

同事在钉钉群里 @ 我，或者直接私聊我，问的多半是「这个报错怎么回事」「这个接口为什么这样」。很多时候我不在电脑前，或者正在忙。希望有一个本地小工具：

1. 从**本机钉钉客户端数据**里读到新消息（不建机器人、不走开放平台、不需要公网）；
2. 判断这条消息是否值得处理（@ 我 / 私聊我，并且命中了我配置的群或人 → 项目目录映射）；
3. 生成一条待办；
4. 调用本机的 **DSH（DeepSeek Harness）** 在对应仓库里只读检查代码，定位问题、给出依据，并草拟一条回复；
5. 我在操作台里审阅，一键复制回复，自己粘贴到钉钉发送；
6. 标记待办完成。

### 1.2 设计目标

| # | 目标 | 说明 |
| --- | --- | --- |
| G1 | 本机、只读、零机器人 | 读取钉钉本地数据库快照，绝不写回钉钉；不对接开放平台 |
| G2 | 规则驱动 | 群 / 人 → 项目目录，命中才生成待办，不打扰无关消息 |
| G3 | 定位可追溯 | 每条待办保留原始消息、项目目录、DSH 原始报告、回复草稿 |
| G4 | 人始终在环 | 工具**绝不自动发送**消息；复制动作由人触发 |
| G5 | 与 DSH 解耦 | DSH 以 `dsh --profile headless` 子进程方式调用，可替换、可超时、可重试 |
| G6 | 一致的设计语言 | 视觉与交互密度对齐 collate：浅色 Alabaster / 深色 Obsidian、暖铜橙强调色、紧凑的桌面工作台 |

### 1.3 非目标（MVP 不做）

- 不自动回复、不模拟键鼠操作钉钉、不修改钉钉数据；
- 不解析语音 / 图片内容（消息里以 `[图片]`、`[语音]` 占位，仍可人工查看）；
- 不做多账号并发（一次只绑定一个本机账号，可在设置里切换）；
- 不做云同步、不做团队共享；
- 不修改代码仓库（只读定位；是否修复由人决定）。

### 1.4 设计原则

- **本地优先**：消息、待办、报告全部落在本机应用数据目录；除 DSH 自己访问模型外，不向任何第三方上传。
- **只读优先**：钉钉快照只读打开；DSH 提示词明确「只读、不改文件、不执行 git 写操作」。
- **可失败、可恢复**：采集失败、DSH 失败都落到可读的错误状态，支持重试，不阻塞其他待办。
- **解耦**：核心领域逻辑放 `core` 库（纯 Rust、可单测）；Tauri 只做壳与调度；前端只通过白名单 RPC 访问。

---

## 2. 用户流程

```
钉钉客户端收到消息
        │
        ▼
[采集] 检测到 dingtalk.db / -wal 变化 → 解密出新快照
        │
        ▼
[识别] 遍历新消息：@我（atIds 含我）或 单聊发来的消息
        │        （过滤：自己发的、系统消息、机器人、已撤回）
        ▼
[匹配] 规则：群/人 → 项目目录（按优先级）
        │ 命中
        ▼
[待办] 写入 todos（状态 pending，按 cid:mid 去重）
        │
        ▼
[检测] 后台 worker 取 pending → detecting → 启动 DSH（cwd=项目目录）
        │
        ▼
[草稿] 解析 DSH 输出 → 定位报告 + 建议回复 → reviewing
        │
        ▼
[审阅] 操作台：看原始消息 / 报告 / 草稿 → 点「复制并完成」
        │
        ▼
[完成] done（记录完成时间）
```

任何时候可：忽略待办（`ignored`）、重新检测（`pending`）、删除待办。

---

## 3. 总体架构

```
┌─────────────────────────────────────────────────────────────────────┐
│  Tauri v2 原生窗口（DingTalkMate.exe）                                │
│                                                                     │
│  ┌───────────────────────────┐      invoke('dingtalkmate_rpc')       │
│  │  渲染进程 (React + TS)     │ ◀──────────────────────────────┐    │
│  │  Inbox / Rules / Settings │                                │    │
│  └───────────────────────────┘      event 'dingtalkmate://changed'  │
│                                                                 │    │
│  ┌─────────────────────────── src-tauri/src ──────────────────┐ │    │
│  │  RPC 白名单路由 / 窗口控制 / 剪贴板 / 文件夹选择            │ │    │
│  │  AppState = Arc<Service> + 后台 worker                     │ │    │
│  │   ├─ ingest loop：每 N 秒检查钉钉文件指纹 → 采集 → 生成待办 │ │    │
│  │   └─ detect loop：每 1 秒取 pending → 调 DSH → 写回草稿     │ │    │
│  └────────────────────────────┬───────────────────────────────┘ │    │
│                               │ 直接函数调用                      │    │
│  ┌────────────────────────────▼───────────────────────────────┐  │    │
│  │  dingtalk-mate-core（纯 Rust 库，可单测）                    │  │    │
│  │  dingtalk: 账号发现 / 密钥派生 / AES-ECB 解密 / WAL 重建    │  │    │
│  │           / 快照读取 / 消息解析                              │  │    │
│  │  store: 应用 SQLite（rules / todos / settings / meta）      │  │    │
│  │  ingest: 规则匹配 + 待办入库（去重 + 游标）                  │  │    │
│  │  dsh: 提示词构造 / 子进程调用 / 输出解析                     │  │    │
│  │  service: 面向 RPC 的用例编排                                │  │    │
│  └───────┬──────────────────────────┬─────────────────────────┘  │    │
└──────────┼──────────────────────────┼────────────────────────────┘
           │ 只读                          │ spawn
           ▼                               ▼
  %APPDATA%/DingTalk/...           dsh --profile headless -
  DBFiles/dingtalk.db (+ -wal)     （cwd = 项目目录，stdin = 提示词）
           │                               │
           ▼                               ▼
   app_data_dir/                   DSH 模型读取仓库 → stdout
   ├─ snapshots/dingtalk_*.db
   └─ dingtalkmate.db（待办/规则/设置）
```

### 3.1 分层职责

| 层 | 路径 | 职责 | 不做什么 |
| --- | --- | --- | --- |
| 领域核心 | `core/` | 解密、快照读取、消息识别、规则匹配、待办存储与状态机、DSH 调用与解析、用例编排 | 不依赖 Tauri、不读窗口/剪贴板 |
| 原生壳 | `src-tauri/` | 窗口、白名单 RPC、后台 worker 调度、事件推送、系统能力（剪贴板/文件夹选择） | 不写业务规则 |
| 前端 | `src/` + `shared/` | 工作台 UI、状态管理、类型契约、RPC 调用 | 不直接访问数据库/文件系统 |
| 参考 | `docs/` | 本设计文档、验收清单 | — |

---

## 4. 技术选型（对齐 collate）

| 项 | 选择 | 理由 |
| --- | --- | --- |
| 原生壳 | Tauri v2（`decorations: false`、`visible: false` 首帧后显示） | 与 collate 一致，体积小、复用系统 WebView |
| 前端 | React 19 + TypeScript + Vite 8 + zustand | 与 collate 一致 |
| 图标 / 渲染 | lucide-react；react-markdown + remark-gfm | 报告与草稿用 Markdown 呈现 |
| 领域核心 | Rust 2024 edition + rusqlite（bundled） | 与 collate 一致；单二进制、静态链接 SQLite |
| 存储 | 应用 SQLite（`dingtalkmate.db`） | 事务、查询、迁移简单 |
| 加密 | `aes` + `md-5` + `sha1` + `pbkdf2` + `hex` + `base64` | 与钉钉本地库解密算法一致 |
| 进程 | tokio（`process` / `time` / `sync`） | 超时杀进程、后台 worker |
| 系统能力 | `rfd`（选目录）、`arboard`（剪贴板） | 与 collate 一致 |

---

## 5. 钉钉本地数据接入

> 参考 `qqshow/dingtalk-agent` 的 `internal/decrypt`、`internal/config`、`internal/store` 实现，用 Rust 重写。

### 5.1 账号目录发现

候选根目录（按顺序去重）：

- `%APPDATA%/DingTalk`
- `%LOCALAPPDATA%/DingTalk`
- `~/AppData/Roaming/DingTalk`（兜底）
- macOS：`~/Library/Application Support/DingTalk`、`DingTalkMac`、沙盒容器
- Linux：`~/.config/DingTalk`

在根目录下查找以 `_v3` / `_v2` 结尾、且存在 `DBFiles/dingtalk.db` 的子目录；以数据库（或 `-wal`）最近修改时间倒序，默认选最新一个。设置中可手动指定目录（手动指定时不再自动切换）。

### 5.2 密钥派生

每个 4096 字节的 SQLite 页用 **AES-128-ECB** 加密，v3 / v2 只差密钥派生：

- **v3**（`<hash>_v3`）：
  1. 读取 `<账户目录>/user_config`：内容是 base64 编码的 JSON，取 `salt` 字段；
  2. `dk = PBKDF2-HMAC-SHA1(password = uid + salt, salt = "666DingT" (即 "666DingTalk888" 前 8 字节), iterations = 1000, dkLen = 32)`；
  3. `key = lowercase_hex(md5(dk))` 的前 16 个 ASCII 字符（即 16 字节 AES key）。
- **v2**（`<uid>_v2`）：`key = lowercase_hex(md5(uid))` 的前 16 个 ASCII 字符。

**uid 解析**：优先用设置中保存的 uid；校验方式为「用 key 解 `dingtalk.db` 前 16 字节 == `SQLite format 3\0`」。校验失败或未设置时，从客户端日志候选：

- 扫描 `<根目录>/log/cef_debug.log*`（最多最近 12 个）与 `gaea.log*`（最多最近 3 个）；
- 正则（权重从高到低）：`real_uid=(\d{6,14})` (10000)、`myOpenId=(\d{6,14})` (10000)、`[?&]uid=(\d{6,14})` (10)、`&cid=(\d{6,14}):` (1)；
- 按累计权重排序取前 30 个候选，逐个用 `CheckKey` 验证；命中即持久化。
- v2 目录名本身就是 uid，作为首个候选。

### 5.3 页面解密

1. 顺序读取 `DBFiles/dingtalk.db`，每页 4096 字节，逐页对每 16 字节块做 AES-128-ECB 解密（不足一页的尾部照抄），写入新文件 `snapshots/dingtalk_<ts>.db`；
2. 若存在 `dingtalk.db-wal` 且大于 32 字节：
   - 读 32 字节 WAL 头；按魔数判断校验和字节序：`0x377F0682` → little-endian，`0x377F0683` → big-endian；
   - 页大小取头部 `[8..12]`（值为 1 时表示 65536）；
   - 先对头部前 24 字节算校验和（s0=s1=0），之后每帧：读 24 字节帧头 + page_size 字节页数据；解密页；更新校验和 `walChecksum(帧头前 8 字节)` 再 `walChecksum(页数据)`；把新的 s0/s1 以**大端**写回帧头 `[16..20]` / `[20..24]`；
   - 写 `snapshots/dingtalk_<ts>.db-wal`；截断的帧（拷贝时正在写）忽略。
3. 用 rusqlite 打开快照：
   - `PRAGMA wal_checkpoint(TRUNCATE)` 把 WAL 合并进主库；
   - `PRAGMA journal_mode=DELETE` 切回回滚日志（只读打开不需要 -shm）；
   - 校验 `sqlite_master` 存在 `tbconversation`，并能 `SELECT count(*) FROM tbconversation`。
4. 失败重试最多 3 次（间隔 1s / 2s / 3s，应对拷贝瞬间的半写状态）；成功后发布为当前快照，旧的快照文件清理（Windows 上被占用的留到下次）。

> 当前本机 `dingtalk.db` 约 152 MB + WAL 2.5 MB，解密为纯内存顺序运算，预期 1–2 秒。

### 5.4 数据模型（解密后库中相关表）

| 表 | 字段（本工具用到的） | 用途 |
| --- | --- | --- |
| `tbconversation` | `cid, type, title, memberCount, lastModify, unreadCount, top, ownerId, isNotification, extension, status` | 会话；`status = 1`；`type = 1` 为单聊，否则群聊；单聊 `cid` 形如 `uidA:uidB` |
| `tbuser_profile_v2` | `uid, nick, realName, userType` | 用户；`userType = 0` 为真人，非 0 为机器人/系统账号 |
| `tbuser_group_nick` | `cid, uid, groupNick` | 群昵称（显示名优先群昵称） |
| `tbmsg_000` … `tbmsg_127` | `mid, cid, senderId, createdAt, contentType, content, recallStatus, atIds, attachments, creatorType` | 分表消息；表名长度为 9（`tbmsg_` + 3 位数字） |
| `im_image_info` | `cid, mid, url, local_path, image_type` | 图片本地缓存（MVP 不使用） |

**消息识别规则**：

- 只取 `recallStatus = 0`；
- 系统消息：`creatorType = 2` 或 `contentType ∈ {102, 104, 1202}` → 丢弃；
- 自己发的：`senderId == myUid` → 丢弃；
- 发送者是机器人 / 系统账号（`userType != 0`）→ 丢弃；
- **@我**：`atIds` 是 JSON 对象 `{ "<uid>": "<显示名>", ... }`，包含 key == `myUid` 即 `mentions_me = true`；`atIds` 含 `-1` / 名称为 `所有人` / `all` 或文本含 `@所有人` → `mentions_all = true`（MVP 默认不触发，避免 @所有人 刷屏；规则可扩展）；
- **私聊**：会话 `type = single` 且发送者不是自己；
- 文本提取（`contentType`）：
  - `1` 文本 → `content.text`；
  - `1200` 富文本 / `1201` 交互卡片 / `1202` 系统提示 → `attachments[0].extension.markdown`（去掉 `> ###### `、`---` 行）→ 否则 `title` / `desc`；
  - `3100` 引用消息 → `extension.desc` / `title` / `content.text`；
  - `2` 图片 → `[图片]`；`501` 文件 → `[文件]`；`300` 工作通知 → 卡片文本或 `[语音]`；`1400` 审批 → `markdown` / `title`；`1101` 通话 → `[通话记录]`；其它未知类型回退 `content.text`；
  - 清理非法 UTF-8，压缩首尾空白。
- 附件：从消息列 `attachments` 或 `content.attachments[].extension` 提取 `f_name` 作为文件名提示（拼到文本末尾 `[文件: a, b]`）。

### 5.5 增量游标与去重

应用元数据（`meta` 表）：

- `cursor_ms`：已处理消息的最大 `createdAt`。**首次启动**（无 cursor）设为当前时间（毫秒），只处理此后出现的新消息，不倒灌历史；用户可在设置里点「将起点设为当前时间」重置。
- `source_fingerprint`：钉钉源文件的指纹（`db` 与 `-wal` 的 `size:mtime_ms`，加上 `uid`）。每次轮询先比对指纹，一致就跳过解密；不一致才构建新快照并扫描。
- 每次扫描条件 `createdAt >= cursor_ms`，结果按 `cid:mid` 在 `todos.msg_key` 唯一索引上去重（覆盖同毫秒多条消息）。
- 扫描后把 `cursor_ms` 推进到本批最大 `createdAt`（仅当有消息时）。

> 注意：钉钉客户端写入存在延迟，游标回退/重复扫描是安全的（唯一索引挡住重复）。第一次同步之后，轮询间隔默认 5 秒，解密约 1–2 秒。

### 5.6 风险与限制

- 钉钉客户端升级可能改变数据结构或密钥派生 → 在设置页显示「数据源检测」结果（目录、版本、uid、解密校验、会话数、最近消息时间），失败时给出原因；
- 读取 `%APPDATA%/DingTalk` 在部分机器上可能被安全软件拦截 → 报错并提示；
- 仅读取本机当前登录账号的数据；企业合规请自行确认。

---

## 6. 规则模型与匹配

### 6.1 Rule

| 字段 | 类型 | 说明 |
| --- | --- | --- |
| `id` | TEXT (uuid) | 主键 |
| `kind` | `group` / `direct` | 群聊规则 / 单聊（人）规则 |
| `target_id` | TEXT | 会话 `cid`（推荐，来自会话选择器） |
| `target_name` | TEXT | 展示名（群名 / 人名） |
| `project_path` | TEXT | 项目目录绝对路径 |
| `enabled` | INTEGER 0/1 | 是否启用 |
| `created_at` / `updated_at` | INTEGER ms | |
| `prompt` | TEXT | 该规则专属补充提示词（最多 4000 字），追加到检测提示词 |
| `engine` | `builtin` / `dsh` | 检测引擎：内置只读模型 / DSH（旧规则迁移默认 `dsh`） |

### 6.2 匹配顺序

对一条新消息（发送者不是自己、不是机器人、不是系统）：

**A. 群聊消息（含 @我）**：

1. 若 `mentions_me`（或后续支持 @所有人）：按 `cid` 找 `kind=group` 且启用的规则 → 命中；
2. 否则（或群规则未命中）：按发送者 uid 找 `kind=direct` 且启用的规则（`target_id` 等于发送者 uid 或单聊 cid）→ 命中（支持「不管在哪个群，这个人 @ 我都归到他的项目」）；
3. 仍未命中 → 忽略这条消息。

**B. 单聊消息**：

1. 按会话 `cid` 或对方 uid 找 `kind=direct` 且启用的规则 → 命中；
2. 未命中 → 忽略。

> 匹配命中多条时取 `enabled=1` 中 `updated_at` 最新的一条（同一目标不鼓励重复配置，UI 会提示）。

---

## 7. 待办状态机

```
              ┌─────────┐   worker 取走   ┌───────────┐   成功   ┌───────────┐
  新消息命中 → │ pending │ ─────────────▶ │ detecting │ ───────▶ │ reviewing │
              └─────────┘                 └───────────┘          └───────────┘
                   ▲                             │ 失败/超时           │
                   │ 重新检测                    ▼                    │ 复制并完成
                   │                        ┌────────┐                ▼
                   └────────────────────────│ failed │           ┌──────┐
                                            └────────┘           │ done │
                                                                 └──────┘
   任意非检测中状态 → ignored（忽略）
```

| 状态 | 含义 | 允许的操作 |
| --- | --- | --- |
| `pending` | 已生成待办，等待检测 | 立即检测、忽略、删除 |
| `detecting` | DSH 正在运行 | 取消（置回 pending 并终止子进程，可选）、忽略（不推荐） |
| `reviewing` | 已生成报告与回复草稿，等待人审阅 | 复制并完成、重新检测、忽略 |
| `failed` | 检测失败（超时/DSH 报错/输出为空） | 重新检测、忽略 |
| `done` | 人工已复制并标记完成 | 重新检测（重开）、删除 |
| `ignored` | 人工忽略 | 重新检测（重开）、删除 |

- 每条待办主键 `id`（uuid）；`msg_key = cid + ":" + mid` 唯一；`status` 变更写 `updated_at`；
- 记录 `copied_at`（首次点复制的时间）与 `completed_at`；
- 「复制并完成」：复制草稿 → `status = done`，`completed_at = now`；也支持仅复制不完成（状态不变，记 `copied_at`）。

### 7.1 Todo 字段

| 字段 | 说明 |
| --- | --- |
| `id`, `msg_key`, `msg_id`, `cid` | 标识 |
| `conv_type` (`group`/`single`), `conv_title` | 会话 |
| `sender_id`, `sender_name`, `project_path` | 来源与目标 |
| `content` | 消息文本（已渲染 @ 名称） |
| `msg_time` | 消息时间（ms） |
| `status`, `error` | 状态与错误 |
| `report_md` | DSH 输出的定位报告（Markdown） |
| `reply_draft` | DSH 输出的建议回复（纯文本） |
| `trigger` | `mention` / `direct` / `mention_all`（预留） |
| `created_at`, `updated_at`, `copied_at`, `completed_at` | 时间 |
| `engine` | 生成待办时快照的检测引擎（`builtin` / `dsh`） |
| `custom_prompt` | 生成待办时快照的规则专属提示词 |
| `dsh_duration_ms` | 最近一次检测耗时 |

---

## 8. DSH 检测

### 8.1 调用方式

- 可执行文件解析顺序：设置里的 `dsh_command`（可为绝对路径）→ 在 `PATH` 中找 `dsh.cmd` / `dsh.exe` / `dsh` → 已知目录 `%LOCALAPPDATA%/pnpm/dsh.cmd`、`%APPDATA%/npm/dsh.cmd`；
- 参数：`--profile headless -`（`-` 表示从 stdin 读任务）；
- 工作目录：`project_path`；
- stdin：写入提示词后关闭；
- stdout：最终回答；stderr：诊断信息（出错时截取尾部 2KB 展示）；
- Windows 下加 `CREATE_NO_WINDOW` 避免弹黑框；
- 超时：默认 300 秒（设置可改，30–1800），超时杀进程并 `failed`；
- 一次只跑一个检测（顺序 worker），简单可控；
- 结果落库后状态变为 `reviewing`；为空输出视为失败。

### 8.2 提示词契约

```
你是一名资深研发工程师。请只读分析下面这条钉钉消息，在项目代码中定位问题，并起草一条可以直接回复对方的消息。

项目目录（当前工作目录）：{project_path}
来源：{群聊「群名」 | 与「某人」的单聊}
发送人：{sender_name}
时间：{time}
消息内容：
"""
{content}
"""

要求：
1. 只读：不要修改、创建或删除任何文件，不要执行 git 写操作。
2. 先搜索（rg / grep）再读相关文件，结论要给出 文件:行号 证据。
3. 输出 Markdown，严格按以下两个二级标题组织：
## 定位结论
（问题原因、证据 `文件:行号`、修复建议；信息不足时说明还需要什么）
## 建议回复
（以第一人称写一段可以直接复制到钉钉发送的中文回复，简洁、礼貌，不要用表格）
```

### 8.3 输出解析

- 用 `## 建议回复` 切分：之前的为 `report_md`，之后的为 `reply_draft`（去掉首尾空行）；
- 找不到该标题：整个输出作为 `report_md`，`reply_draft` 取「定位结论」中最后一段或为空（前端提示「未解析到建议回复，可手动填写」）；
- 若出现多个 `## 建议回复`，取最后一个；
- 回复草稿前端可编辑（写回 `reply_draft`）。

### 8.4 演示 / Mock 模式

设置里有「演示模式」开关：开启后检测器不调用 DSH，等待约 1.2 秒返回一段固定风格的中文报告与回复。用于界面预览与流程自测；设置页与界面顶栏会明确标识。

### 8.5 安全边界

- 只读要求只写在提示词里，DSH 是否真的只读取决于其 profile 与工具权限；建议给 headless profile 配置只读工具策略（后续可在设置中指定自定义参数实现）；
- 检测失败不得影响主流程；同一时刻只跑一个 DSH 子进程。

---

## 9. 本地存储

应用数据目录：Tauri `app_data_dir()`（Windows 为 `%APPDATA%/app.dingtalkmate.desktop`），开发模式下可用 `DINGTALKMATE_DATA_DIR` 覆盖。

```
<data>/
├─ dingtalkmate.db        # 应用 SQLite
├─ snapshots/            # 解密快照 dingtalk_<ts>.db（每次同步后清理旧文件）
└─ logs/                 # 预留
```

### 9.1 DDL

```sql
PRAGMA journal_mode=WAL;

CREATE TABLE IF NOT EXISTS settings (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL                      -- JSON
);

CREATE TABLE IF NOT EXISTS meta (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS rules (
  id           TEXT PRIMARY KEY,
  kind         TEXT NOT NULL CHECK (kind IN ('group','direct')),
  target_id    TEXT NOT NULL,
  target_name  TEXT NOT NULL DEFAULT '',
  project_path TEXT NOT NULL,
  enabled      INTEGER NOT NULL DEFAULT 1,
  created_at   INTEGER NOT NULL,
  updated_at   INTEGER NOT NULL,
  prompt       TEXT NOT NULL DEFAULT '',
  engine       TEXT NOT NULL DEFAULT 'dsh'
);

CREATE TABLE IF NOT EXISTS conversations (   -- 最近一次快照的会话缓存，供规则选择器使用
  cid          TEXT PRIMARY KEY,
  type         TEXT NOT NULL,                -- single | group
  title        TEXT NOT NULL DEFAULT '',
  other_uid    TEXT NOT NULL DEFAULT '',
  member_count INTEGER NOT NULL DEFAULT 0,
  last_modify  INTEGER NOT NULL DEFAULT 0,
  updated_at   INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS todos (
  id             TEXT PRIMARY KEY,
  msg_key        TEXT NOT NULL UNIQUE,       -- cid:mid
  msg_id         INTEGER NOT NULL,
  cid            TEXT NOT NULL,
  conv_type      TEXT NOT NULL,
  conv_title     TEXT NOT NULL DEFAULT '',
  sender_id      INTEGER NOT NULL,
  sender_name    TEXT NOT NULL DEFAULT '',
  project_path   TEXT NOT NULL,
  content        TEXT NOT NULL,
  msg_time       INTEGER NOT NULL,
  trigger        TEXT NOT NULL DEFAULT 'mention',
  status         TEXT NOT NULL DEFAULT 'pending',
  error          TEXT,
  report_md      TEXT,
  reply_draft    TEXT,
  dsh_duration_ms INTEGER,
  created_at     INTEGER NOT NULL,
  updated_at     INTEGER NOT NULL,
  copied_at      INTEGER,
  completed_at   INTEGER,
  engine         TEXT NOT NULL DEFAULT 'dsh',
  custom_prompt  TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_todos_status ON todos(status, created_at);
CREATE INDEX IF NOT EXISTS idx_todos_created ON todos(created_at DESC);
```

`settings` 以 JSON 值存储，默认：

```json
{
  "theme": "system",              // light | dark | system
  "accent": "copper",             // copper | cyan | cobalt
  "dingtalkDir": "",              // 空 = 自动发现
  "uid": "",                      // 空 = 自动解析
  "pollIntervalSecs": 5,          // 3–120
  "dshCommand": "",               // 空 = 自动查找
  "dshTimeoutSecs": 300,          // 30–1800
  "demoMode": false               // 演示模式：不调用 DSH
}
```

> v0.2 新增：`settings` 表另存一个 key = `model` 的 JSON，用于内置只读模型配置（`baseUrl` / `model` / `maxRounds` / `timeoutSecs`，**不含 Key**）；API Key 存放在应用数据目录的 `secrets/` 凭据库（见 §16.3）。旧库打开时由 `ensure_column` 自动补齐 `rules.prompt`、`rules.engine`、`todos.engine`、`todos.custom_prompt` 四列。

---

## 10. 后端服务与 RPC

### 10.1 后台 worker（src-tauri）

- `ingest_loop`：每 `pollIntervalSecs` 一次，调用 `service.poll_source()`：
  - 读取设置 → 发现账号（带缓存）→ 计算指纹 → 若无变化则跳过 → 解密快照 → 扫描新消息 → 匹配规则 → 写入待办 + 刷新会话缓存 → 清理旧快照；
  - 结果变化时通过 `app.emit("dingtalkmate://changed", ())` 通知前端；状态（上次同步时间、错误、会话数）由 `app.bootstrap` 读取。
  - 立即执行一次（启动时），之后按间隔。
- `detect_loop`：每 1 秒检查 `todos` 是否有 `pending`；若有则置 `detecting`、执行检测、写回结果，完成后 emit 事件。
- 设置修改（轮询间隔 / 演示模式等）通过 `Notify` 唤醒循环重新读取。
- 两个 loop 都用 `tokio::spawn`，共享 `Arc<Service>`（内部用 `Mutex` 保护 SQLite 连接/状态）。

### 10.2 RPC 白名单（`dingtalkmate_rpc`）

前端只调用 `invoke('dingtalkmate_rpc', { method, params })`；Rust 侧匹配方法名，未知方法报错。方法契约同时写在 `shared/methods.ts` 与 `shared/api.ts`。

| 方法 | 参数 | 返回 | 说明 |
| --- | --- | --- | --- |
| `app.bootstrap` | — | `Bootstrap` | 设置、规则、待办（含已完成近 200 条）、会话缓存、数据源状态、DSH 状态 |
| `app.copy` | `{ text }` | `{ ok }` | 写系统剪贴板 |
| `app.pickDirectory` | `{ initial? }` | `{ path: string \| null }` | 系统文件夹选择 |
| `app.openPath` | `{ path }` | `{ ok }` | 在资源管理器中打开目录（可选） |
| `app.openExternal` | `{ url }` | `{ ok }` | 用系统默认浏览器打开 http/https 外部链接（检查更新的「打开下载页」） |
| `app.checkUpdates` | — | `{ state: 'unconfigured' \| 'current' \| 'available', version?, url?, notes? }` | 按 `shared/release.json` 的发布源（GitHub Releases API）检查更新，挑选当前平台产物 |
| `window.minimize` / `window.toggleMaximize` / `window.close` | — | — | 窗口控制 |
| `todo.complete` | `{ id, reply? }` | `{ todo }` | 标记完成；`reply` 存在时先保存草稿 |
| `todo.reopen` | `{ id }` | `{ todo }` | 重开（→ pending） |
| `todo.ignore` | `{ id }` | `{ todo }` | 忽略 |
| `todo.recheck` | `{ id }` | `{ todo }` | 重新检测（→ pending，清空错误） |
| `todo.delete` | `{ id }` | `{ ok }` | 删除 |
| `todo.saveDraft` | `{ id, reply }` | `{ todo }` | 保存人工编辑后的回复草稿 |
| `todo.markCopied` | `{ id }` | `{ todo }` | 记录 copied_at（不强制完成） |
| `rule.save` | `{ id?, kind, targetId, targetName, projectPath, enabled, prompt, engine }` | `{ rule }` | 新建 / 更新 |
| `rule.delete` | `{ id }` | `{ ok }` | 删除 |
| `rule.toggle` | `{ id, enabled }` | `{ rule }` | 启停 |
| `settings.save` | `Partial<Settings>` | `{ settings }` | 合并保存并唤醒 worker |
| `source.refresh` | — | `{ status }` | 立即同步一次钉钉数据（不等待下一次轮询） |
| `source.resetCursor` | — | `{ ok }` | 将 `cursor_ms` 重置为当前时间 |
| `dsh.probe` | — | `{ resolved: string \| null, version?: string, error?: string }` | 检测 DSH 可执行文件 |
| `model.save` | `{ baseUrl, model, maxRounds, timeoutSecs, apiKey?, clearKey? }` | `ModelInfo` | 保存内置模型配置；`apiKey` 留空不改已有 Key，`clearKey` 清除；Key 加密存本地凭据库，绝不回传 |
| `model.probe` | `{ baseUrl?, model?, timeoutSecs?, apiKey? }` | `ModelProbe` | 发一条极小 chat 请求测试连接（未传 apiKey 时用已保存的 Key） |
| `demo.seed` | — | `{ ok }` | 插入 3 条演示待办（不同状态） |

### 10.3 数据源状态（`SourceStatus`）

```
{ configured: boolean, dir: string | null, version: "v3"|"v2"|null, uid: string | null,
  ok: boolean, error: string | null, lastSyncAt: number | null, lastSyncError: string | null,
  conversationCount: number, messageCount: number, latestMessageAt: number | null,
  cursorMs: number | null, fingerprint: string | null }
```

---

## 11. 前端设计

### 11.1 视觉规范（沿用 collate）

- 字体：`PingFang SC / Microsoft YaHei UI / Segoe UI`，等宽 `JetBrains Mono / Cascadia Mono / Consolas`；
- 字号阶梯：11 / 12 / 13 / 14 / 16 / 20 px；基础 13px；圆角 6 / 8 / 12 px；控件高 32 / 28 px；
- 浅色（Alabaster Studio）：`--bg #ffffff`、`--chrome #f4f5f7`、`--sidebar #f8f9fb`、`--surface-hover #f5f7fa`、`--ink #111622`、`--sub #4a5365`、`--muted #768094`、`--line rgba(15,23,42,.075)`；主色暖铜橙 `--accent #c2511a / --primary #cc5820`；
- 深色（Obsidian / Visual Studio Dark）：`--bg #1e1e1e`、`--chrome #2d2d30`、`--sidebar #252526`、`--surface #2d2d30`、`--surface-hover #37373d`、`--ink #dcdcdc`、`--accent #f0945a / --primary #df6f32`；
- 强调色可切换：`copper`（默认）/ `cyan` / `cobalt`（与 collate 相同的三套 token）；
- 语义色：`--ok #15803d`、`--warn #b45309`、`--bad #dc2626`（深色对应 #57b87a / #e2c08d / #f48771）；状态用「圆点 + 浅色胶囊」表达；
- 图标：lucide-react，16–18px，1.75 线宽；
- 密度：桌面工作台感，留白 12–16px，不做大圆角卡片堆叠。

### 11.2 布局

```
┌──────────────────────────────────────────────────────────────────────────────┐
│ TitleBar  （40px，可拖拽）：◇ DingTalkMate · 被 @ 工作台     ● 监听中   ─ □ ✕  │
├─────────────┬──────────────────────────────┬─────────────────────────────────┤
│ Sidebar     │  列表栏 (360px)               │  详情区                          │
│ 216px       │  ┌ 待办  ● 3 ─────────────┐  │  ┌ 标题 + 状态胶囊 ────────────┐  │
│             │  │ [全部] [待审阅] [检测中] │  │  │ 群名 · 张三 · 12-17 16:42  │  │
│ ◆ 待办  3   │  ├─────────────────────────┤  │  │ 项目 D:/repo/xxx           │  │
│ ⚙ 规则      │  │ ▌ 群名 · 张三    [待审阅]│  │  └───────────────────────────┘  │
│ ⚙ 设置      │  │   “登录接口报 500…”      │  │  原始消息（引用卡片）            │
│             │  │   D:/repo/shop  2 分钟前 │  │  ┌ DSH 定位报告（Markdown）───┐  │
│             │  │ ▌ 李四           [检测中]│  │  └───────────────────────────┘  │
│             │  │   “这个翻译接口…”        │  │  ┌ 建议回复 ─ [复制回复]─────┐  │
│             │  └─────────────────────────┘  │  │  textarea（可编辑）         │  │
│ ● 数据源正常 │                              │  └───────────────────────────┘  │
│   16:42 同步 │                              │  [复制并完成] [重新检测] [忽略]  │
└─────────────┴──────────────────────────────┴─────────────────────────────────┘
```

- **待办页**：左列筛选（全部 / 待审阅 / 检测中 / 已完成）；卡片显示状态色条、会话名、发送人、文本片段（2 行）、项目短路径、相对时间；空态与首次使用引导（去配置规则 / 刷新数据源）。
- **详情页**：按状态渲染：
  - `pending`：骨架 + 「等待检测」；
  - `detecting`：进度点 + 「DSH 正在读取仓库并定位…」+ 已用时间；
  - `reviewing`：报告（Markdown）+ 可编辑回复框（默认只读样式，聚焦可改）+ 主按钮「复制并完成」（点击复制 → 标完成 → toast）；
  - `failed`：错误信息 + 「重新检测」；
  - `done` / `ignored`：同样可回看报告/草稿，可「重新检测」。
- **规则页**：映射列表（群头像/类型图标、目标名、项目路径、启用开关、编辑/删除）；「新增规则」打开模态框：
  - 类型：群聊（@我）/ 单聊（人）；
  - 对象：从 `conversations` 下拉搜索选择（显示群名/人名 + 最近活跃时间），或手动填 cid/uid；
  - 项目目录：文本框 + 「选择…」（`app.pickDirectory`）；
  - 启用开关；保存。
- **设置页**：分区卡片（数据源 / 采集 / DSH 检测 / 外观 / 维护），说明文字用小号 muted；底部展示版本。
- **Toast**：右下角，2 秒自动消失。

### 11.3 前端状态

`zustand` store：`bootstrapped / settings / rules / todos / conversations / source / dsh / selectedTodoId / filter / page / toasts`。`app.bootstrap` 首次加载；监听 `dingtalkmate://changed` → 重新 bootstrap（简单可靠，数据量小）。

---

## 12. 安全、隐私与合规

- 所有数据落本机应用数据目录；不提供任何对外监听端口；
- 钉钉数据库**只读**拷贝解密，绝不写回；解密快照仅存在 `snapshots/`，旧文件自动清理；
- 工具**不自动发消息**，「复制」由人点击；剪贴板写入内容就是当前草稿；
- DSH 在项目目录内执行，其工具权限由 DSH profile 决定；提示词要求只读，但不构成硬隔离 —— 文档与 UI 需明确告知；后续可在设置里附加 DSH 只读参数 / 沙箱；
- 只处理本机当前登录的钉钉账号数据；
- 在共享电脑上使用请注意 `snapshots/` 与 `dingtalkmate.db` 中聊天内容的可见性。

---

## 13. 测试策略

| 层 | 内容 |
| --- | --- |
| 单元测试（Rust `core`） | 密钥派生向量（与 Go 参考实现同输入同输出）；AES 页面加解密回环；WAL 解密校验和（构造小 WAL）；消息解析（文本/富文本/引用/atIds/系统/机器人过滤）；规则匹配优先级；DSH 输出解析；待办状态机非法转移；设置默认值与夹取 |
| 集成测试（Rust `core`） | 用 SQLite 现场构造一个迷你「钉钉库」（`tbconversation` / `tbuser_profile_v2` / `tbmsg_000`），按 v3 规则加密页面 + 写 WAL → 用我们的代码解密、同步、匹配规则 → 断言生成待办；重复扫描不重复生成；游标推进 |
| 真实数据验证（本机） | 只读验证：解析本机钉钉账号、解密快照、统计会话/消息数（打印最近消息时间），不打印隐私内容全文 |
| 前端 | `tsc --noEmit`、`vite build`；手工验证启动、空态、演示数据、规则新增、复制草稿 |
| 构建 | `cargo test --workspace`、`cargo build --release --no-bundle`（或 `npm run build`） |

---

## 14. 目录结构

```
dingtalk-mate/
├─ docs/DESIGN.md
├─ README.md
├─ build/icon.svg / icon.png / icon.ico
├─ build.bat
├─ Cargo.toml                  # workspace: core + src-tauri
├─ core/
│  ├─ Cargo.toml
│  └─ src/
│     ├─ lib.rs
│     ├─ model.rs              # DTO 与共享类型
│     ├─ error.rs
│     ├─ settings.rs
│     ├─ dingtalk/
│     │  ├─ mod.rs
│     │  ├─ account.rs         # 目录发现 / UID 解析
│     │  ├─ crypto.rs          # 密钥派生 / AES-ECB 页 / WAL
│     │  └─ snapshot.rs        # 解密构建 + 只读查询 + 消息解析
│     ├─ store.rs              # 应用 SQLite
│     ├─ ingest.rs             # 规则匹配 + 生成待办
│     ├─ dsh.rs                # 提示词 / 调用 / 解析
│     └─ service.rs            # 用例编排（bootstrap / todo / rule / settings）
├─ src-tauri/
│  ├─ Cargo.toml
│  ├─ build.rs
│  ├─ tauri.conf.json
│  ├─ capabilities/default.json
│  ├─ icons/
│  └─ src/{main.rs, lib.rs, rpc.rs, worker.rs}
├─ shared/{api.ts, methods.ts}
├─ src/
│  ├─ main.tsx
│  ├─ App.tsx
│  ├─ bridge.ts
│  ├─ state.ts
│  ├─ styles.css
│  ├─ app.css
│  └─ components/{TitleBar,Sidebar,Inbox,TodoDetail,RulesPage,SettingsPage,Modal,Toast,MarkdownText,...}.tsx
├─ index.html
├─ package.json
├─ tsconfig.json
├─ vite.config.ts
└─ tests/（前端可选）
```

---

## 15. 里程碑

| 阶段 | 内容 | 状态 |
| --- | --- | --- |
| M0 | 设计文档、工程骨架 | 本次 |
| M1 | 钉钉解密 + 快照 + 游标 + 规则 + 待办 + DSH 调用 + 操作台（MVP） | 本次 |
| M2 | 托盘常驻、开机自启、系统通知 | 规划 |
| M3 | 多项目/多规则优先级、@所有人 开关、回复模板 | 规划 |
| M4 | DSH 只读参数/沙箱配置、统计面板、导出 | 规划 |
| M5 | 内置只读模型引擎、本地凭据库、规则专属提示词（双引擎） | v0.2 已完成 |

---

## 16. 内置只读模型引擎与规则专属提示词（v0.2）

### 16.1 目标

- 不强制依赖 DSH：每条规则可选 **内置只读模型** 或 **DSH**，按待办切换检测路径。
- 每条规则可写一段**专属提示词**（最长 4000 字），追加到检测提示词里。典型用法：两个群映射同一个项目目录，但一个看 `release/1.2` 分支、一个看 `main`，把分支要求写进各自规则的提示词即可。
- 参考 collate：模型自行调用只读工具取证；API Key 本地加密封装。

### 16.2 规则与待办

- `rules.prompt`、`rules.engine`（`builtin` / `dsh`；旧库迁移默认 `dsh`）。
- 生成待办时，把规则的 `engine` 与 `prompt` **快照**到 `todos.engine` / `todos.custom_prompt`；重新检测沿用快照，之后改规则不影响历史待办。
- 演示模式优先级最高：开启时任何引擎都返回占位报告（不走网络 / 不调 DSH）。
- 非演示模式：`engine = builtin` 走内置模型；否则走 `dsh --profile headless -`（提示词同样包含规则专属说明）。

### 16.3 模型配置与凭据库

- 配置保存在 `settings` 表 key = `model`：`{ baseUrl, model, maxRounds(1–20，默认 8), timeoutSecs(15–600，默认 120) }`。
- 默认 DeepSeek（对齐 Collate）：`https://api.deepseek.com` / `deepseek-flash`（可选 `deepseek-v4-pro`）；任何 OpenAI Chat Completions 兼容接口均可（智谱 GLM、本机 Ollama 等）。
- **API Key 不进设置文件**，存于 `secrets/`：
  - `secrets/vault.key`：32 字节随机主密钥；Windows 下经 DPAPI `CryptProtectData`（当前用户作用域）封装后落盘；其他平台以 0600 权限保存。
  - `secrets/entries.json`：`{ 名称: base64(nonce[12] || AES-256-GCM 密文) }`，随机 96-bit nonce。
  - 明文只在内存短暂存在，用完 `zeroize` 清零。
  - 回传给前端的 `ModelInfo` 只包含 `hasKey: boolean`，绝不包含 Key。
  - 无法解封旧主密钥（换系统用户 / 文件损坏）时重新生成，已存 Key 需重填。

### 16.4 调用协议

- `POST {baseUrl}/chat/completions`，`Authorization: Bearer <key>`，body：`{ model, messages, tools, tool_choice: "auto", stream: false }`。
- 响应取 `choices[0].message`：
  - 有 `tool_calls`：把 assistant 消息回放（`content` 为空补 `""`），逐个执行 `{name, arguments}`，追加 `{ role: "tool", tool_call_id, content }`，继续下一轮；
  - 无 `tool_calls`：`content` 即最终输出；单次待办最多 `maxRounds` 轮，耗尽仍无结论则报错。
- 兼容处理：`arguments` 非法 JSON 时把错误文本回给模型；`content` 为 null 视为空；工具执行失败以 `工具执行失败：…` 文本回给模型。
- 错误映射：401/403/404/429 加中文提示 + 服务端 `error.message`；其余状态码/超时/连接失败/响应非 JSON 都转成可读的检测失败原因。
- 最终输出与 DSH 共用 `parse_output`：按最后一个 `## 建议回复` 标题切分 `report_md` 与 `reply_draft`。
- `model.probe`：发送 `messages:[{role:user,content:"ping"}], max_tokens:1` 的最小请求验证地址、模型与 Key，返回 `{ ok, message, latencyMs }`。

### 16.5 只读工具（`core/src/builtin.rs`）

| 工具 | 作用 | 限制 |
| --- | --- | --- |
| `list_dir` | 列目录（目录在前） | 跳过 `.git` / `node_modules` / `target` / `dist` 等忽略目录与隐藏项；最多 200 项 |
| `read_file` | 带行号读取文本文件 | 路径必须在项目根内；≤1.5 MB 文本、非二进制；默认 300 行、单次最多 400 行；输出上限 18k 字符 |
| `search_code` | 正则搜索（默认不区分大小写） | 递归跳过忽略目录与隐藏项、二进制、>1.5 MB 文件；最多 60 条、上限 18k 字符 |
| `git_branches` | 当前分支 + 本地/远程分支 | 只读 `for-each-ref` / `rev-parse` |
| `git_show` | `git show ref:path` 或 `git ls-tree -r --name-only ref` | ref 校验：不能以 `-` 开头，禁止空白与 shell 元字符；path 必须相对且不含 `..` / 盘符 |
| `git_grep` | `git grep -n -I -E -e <pattern> [ref] [-- path]` | 无匹配（退出码 1 且 stderr 空）返回「未找到匹配」 |
| `git_log` | `git log --oneline --decorate=short -n ≤30 [ref] [-- path]` | 只读 |
| `git_diff` | `git diff [--stat] from...to` 或 `from` 对工作区 | 只读；输出截断 18k 字符 |

- 所有文件系统路径：拒绝绝对路径 / 盘符，`canonicalize` 后校验 `starts_with(项目根)`，阻止 `../` 越狱与符号链接逃逸。
- git 子进程：`git -C <root> --no-pager -c core.quotepath=false …`，环境 `GIT_OPTIONAL_LOCKS=0`、`GIT_TERMINAL_PROMPT=0`、`LC_ALL=C`，超时 20–25 秒杀进程；Windows 下 `CREATE_NO_WINDOW`。
- **不提供任何写工具**：模型即使想改文件、切分支，也没有可调用的通路；所有 git 操作均为只读查询，不改变工作区状态。

### 16.6 提示词

- 系统提示词：角色（资深研发工程师）+ 只读约束（不改文件、不切分支，查分支用 `git_show` / `git_grep` / `git_diff`）+ 输出契约（`## 定位结论` / `## 建议回复`）+（如有）`【本规则专属说明（来自配置，请优先遵守）】<custom_prompt>`。
- 用户提示词：项目目录、来源（群聊「X」/ 与「X」的单聊）、发送人、时间、消息内容。
- DSH 提示词同样在末尾追加「本规则专属说明」，两种引擎行为一致。

### 16.7 前端

- 规则弹窗：新增「检测方式」分段控件（内置只读模型 / DSH，新规则默认内置只读模型）与「专属提示词（可选，最多 4000 字）」多行输入与示例说明。
- 规则列表：显示引擎徽标（内置模型 / DSH）与提示词摘要行。
- 设置页新增「内置只读模型」卡片：预设（DeepSeek / 智谱 GLM / Ollama 本地）、API 地址、模型、API Key（password，已保存时留空不改）、工具轮数 / 超时、测试连接、保存模型配置、清除已保存的 Key；Key 不回显。
- 待办详情：meta 增加引擎标识；规则提示词非空时以高亮条展示快照文本。

### 16.8 测试

- `secrets`：AES-GCM + DPAPI 往返、跨实例读取、删除、密文不含明文。
- `builtin` 工具：列目录 / 读文件 / 搜索、忽略目录不命中、路径越界与绝对路径拒绝；git 分支/提交内容/搜索/日志/差异只读读取且不切换当前分支（`git checkout` 由测试自身发起模拟）；恶意 ref 与 `../` 路径拒绝。
- agent 循环：脚本化模型响应驱动工具调用、校验 `role=tool` 回填、最终解析、轮数耗尽报错。
- HTTP 端到端：本地 mock Chat Completions 服务校验 `Authorization: Bearer`、tools 请求体、第二轮携带工具结果，返回最终报告与草稿。
- e2e service：规则 `engine` / `prompt` 正确快照到待办。
