export type ThemePref = 'system' | 'light' | 'dark';
export type Accent = 'blue' | 'amber' | 'slate' | 'rose';
export type Page = 'desk' | 'projects' | 'bindings';
export type SettingsTab = 'providers' | 'triage' | 'source' | 'appearance';
export type BindingKind = 'group' | 'direct';
export type GroupTriggerMode = 'mention' | 'all';
export type ConversationType = 'group' | 'single';
export type ThinkingMode = 'default' | 'disabled' | 'enabled' | 'low' | 'medium' | 'high';
export type TaskIntent = 'bug' | 'field' | 'feasibility' | 'sql' | 'general' | 'chitchat';
export type TodoStatus =
  | 'captured'
  | 'pending'
  | 'detecting'
  | 'reviewing'
  | 'failed'
  | 'stopped'
  | 'done'
  | 'voided'
  | 'ignored';
export type Trigger = 'mention' | 'direct' | 'mention_all' | 'followup' | 'group_all' | (string & {});

export interface SourceConfig {
  id: string;
  platform: string;
  enabled: boolean;
  pollIntervalSecs: number;
  options: Record<string, unknown>;
}

export interface Settings {
  theme: ThemePref;
  accent: Accent;
  dingtalkDir: string;
  uid: string;
  pollIntervalSecs: number;
  sources?: SourceConfig[];
  autoRecognizeUnbound: boolean;
  fallbackAllProjects: boolean;
  autoMergeFollowups: boolean;
  filterChitchat: boolean;
  minimizeToTray: boolean;
  auditEnabled: boolean;
}

export interface Project {
  id: string;
  name: string;
  aliases: string[];
  path: string;
  notes: string;
  createdAt: number;
  updatedAt: number;
}

export interface ProjectSaveInput {
  id?: string | null;
  name: string;
  aliases: string[];
  path: string;
  notes: string;
}

export interface Binding {
  id: string;
  source?: string;
  kind: BindingKind;
  targetId: string;
  targetName: string;
  projectIds: string[];
  /** 通过「复制答案时提示添加」沉淀的关联项目 ID */
  autoProjectIds: string[];
  /** 群聊触发时机：mention（仅 @我 时） | all（群内所有消息，不含明确 @他人） */
  triggerMode: GroupTriggerMode;
  hint: string;
  enabled: boolean;
  createdAt: number;
  updatedAt: number;
}

export interface BindingSaveInput {
  id?: string | null;
  source?: string | null;
  kind: BindingKind;
  targetId: string;
  targetName: string;
  projectIds: string[];
  triggerMode?: GroupTriggerMode;
  hint: string;
  enabled: boolean;
}

export interface ModelInfo {
  presetId: string;
  baseUrl: string;
  model: string;
  thinking: ThinkingMode;
  maxRounds: number;
  timeoutSecs: number;
  hasKey: boolean;
  requiresKey?: boolean;
}

export interface ModelSaveInput {
  presetId: string;
  baseUrl: string;
  model: string;
  thinking: ThinkingMode;
  timeoutSecs: number;
  apiKey?: string;
  clearKey?: boolean;
}

export interface ModelProbeInput {
  providerId?: string;
  presetId?: string;
  baseUrl?: string;
  model?: string;
  timeoutSecs?: number;
  apiKey?: string;
  /** 为 true 时忽略本地已保存的 Key（例如点选清除后尚未保存或切换不同源前测活） */
  ignoreStoredKey?: boolean;
}

export interface ModelProviderInfo {
  id: string;
  name: string;
  presetId: string;
  baseUrl: string;
  models: string[];
  thinking: ThinkingMode;
  maxRounds: number;
  timeoutSecs: number;
  hasKey: boolean;
  requiresKey?: boolean;
}

export interface ModelSlotRef {
  providerId: string;
  model: string;
}

export interface ModelAllocation {
  advancedSplit: boolean;
  unified: ModelSlotRef | null;
  triage: ModelSlotRef | null;
  /** 高级设置开启时为 null 表示「暂不启用（仅生成任务）」 */
  analyze: ModelSlotRef | null;
}

export interface ModelConfigInfo {
  providers: ModelProviderInfo[];
  allocation: ModelAllocation;
  triageReady: boolean;
  analyzeEnabled: boolean;
  analyzeReady: boolean;
}

export interface ModelProviderSaveInput {
  id?: string | null;
  name?: string;
  presetId?: string;
  baseUrl: string;
  models: string[];
  thinking?: ThinkingMode;
  timeoutSecs?: number;
  apiKey?: string;
  clearKey?: boolean;
}

export interface ModelAllocationInput {
  advancedSplit: boolean;
  unified?: ModelSlotRef | null;
  triage?: ModelSlotRef | null;
  analyze?: ModelSlotRef | null;
}

export interface ModelProbe {
  ok: boolean;
  message: string;
  latencyMs: number | null;
}

export interface RemoteModelInfo {
  id: string;
  contextTokens?: number | null;
}

export interface ConversationInfo {
  source?: string;
  cid: string;
  type: ConversationType;
  title: string;
  /** 单聊时的对方原始昵称/花名（与姓名/备注不同时用于名称旁辅助展示和搜索） */
  nickName?: string;
  otherUid: string;
  memberCount: number;
  lastModify: number;
}

export interface TaskMessage {
  id: string;
  taskId: string;
  source?: string;
  cid?: string;
  msgId?: string;
  msgKey: string;
  senderId: string | number;
  senderName: string;
  isMine: boolean;
  content: string;
  replyBody?: string;
  /** 该消息附带的本地图片路径（会随消息发送给多模态模型） */
  images?: string[];
  msgTime: number;
  autoMerged: boolean;
}

export interface TodoImageData {
  dataUrl: string;
  mime: string;
  bytes: number;
}

export interface TokenUsage {
  inputTokens: number;
  outputTokens: number;
  totalTokens: number;
  cachedInputTokens?: number;
  reasoningTokens?: number;
}

export interface ToolTraceEntry {
  tool: string;
  project: string;
  args: string;
  resultSummary: string;
}

export interface Todo {
  id: string;
  source?: string;
  msgKey: string;
  msgId: string | number;
  cid: string;
  convType: ConversationType;
  convTitle: string;
  senderId: string | number;
  senderName: string;
  title: string;
  intent: TaskIntent;
  projectPath: string;
  projectIds: string[];
  routingMode: 'bound' | 'fallback' | 'manual' | 'unassigned' | 'revoked' | (string & {});
  routingReason: string;
  content: string;
  /** 触发消息附带的本地图片路径 */
  images?: string[];
  msgTime: number;
  trigger: Trigger;
  status: TodoStatus;
  error: string | null;
  reportMd: string | null;
  replyDraft: string | null;
  sqlSnippet: string | null;
  toolTrace: ToolTraceEntry[];
  messages: TaskMessage[];
  durationMs: number | null;
  usage?: TokenUsage | null;
  usageModel?: string;
  createdAt: number;
  updatedAt: number;
  copiedAt: number | null;
  completedAt: number | null;
  customPrompt: string;
  contextSummary: string;
  /** 触发前短窗口的原始会话前文摘录（直接传给任务分析模型阅读一手上下文） */
  recentContext?: string;
}

export interface SourceStatus {
  sourceId?: string;
  platform?: string;
  configured: boolean;
  dir: string | null;
  version: string | null;
  uid: string | null;
  ok: boolean;
  error: string | null;
  paused: boolean;
  pauseReason: string | null;
  lastSyncAt: number | null;
  lastSyncError: string | null;
  conversationCount: number;
  messageCount: number;
  latestMessageAt: number | null;
  cursorMs: number | null;
  fingerprint: string | null;
}

export interface Bootstrap {
  settings: Settings;
  projects: Project[];
  bindings: Binding[];
  todos: Todo[];
  conversations: ConversationInfo[];
  source: SourceStatus;
  sources?: SourceStatus[];
  model: ModelInfo;
  modelConfig?: ModelConfigInfo;
  cursorMs: number | null;
  appVersion: string;
}

export interface PickDirectoryResult {
  path: string | null;
}

export interface OkResult {
  ok: boolean;
}

/** 检查更新结果（参考 Collate）：unconfigured | current | available。 */
export interface UpdateCheck {
  state: 'unconfigured' | 'current' | 'available';
  version?: string;
  url?: string;
  notes?: string;
}

export interface AuditStats {
  triageLogCount: number;
  detectionRunCount: number;
}

export interface AuditConversationSummary {
  source?: string;
  cid: string;
  type: ConversationType;
  title: string;
  otherUid: string;
  messageCount: number;
  myMessageCount: number;
  todoCount: number;
  triageCount: number;
  lastMessageAt: number;
  boundProjectNames: string[];
}

export interface AuditExportTarget {
  source: string;
  cid: string;
}

export interface AuditExportInput {
  cids: string[];
  targets?: AuditExportTarget[];
  days: number;
  redact: boolean;
  redactProjects: boolean;
  includeBots: boolean;
  compact?: boolean;
  mode?: 'save' | 'copy';
}

export interface AuditTodoExportInput {
  todoId: string;
  redact: boolean;
  redactProjects: boolean;
  mode?: 'save' | 'copy';
}

export interface AuditExportResult {
  markdown: string;
  suggestedFilename: string;
  conversationCount: number;
  messageCount: number;
  todoCount: number;
  triageCount: number;
  detectionRunCount: number;
  savedPath?: string | null;
  savedDir?: string | null;
  cancelled?: boolean;
}

export interface TaskExportSaveResult {
  savedPath: string | null;
  savedDir: string | null;
  cancelled: boolean;
}
