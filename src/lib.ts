import type {
  Accent,
  ModelInfo,
  Project,
  Settings,
  TaskIntent,
  ThinkingMode,
  Todo,
  TodoStatus,
  Trigger,
} from '../shared/api';

/** 与后端 model::is_loopback_base_url 同源：严格校验 http/https 协议并按 URL host 判定回环地址（localhost / 127.x / [::1]）。 */
export function isLoopbackBaseUrl(raw?: string | null): boolean {
  const trimmed = (raw ?? '').trim();
  if (!trimmed) return false;
  try {
    const parsed = new URL(trimmed);
    if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') return false;
    const host = parsed.hostname.toLowerCase();
    const bare = host.replace(/^\[|\]$/g, '');
    if (bare === 'localhost' || bare === '::1') return true;
    const parts = bare.split('.');
    return parts.length === 4 && parts[0] === '127' && parts.every((p) => /^\d+$/.test(p) && Number(p) <= 255);
  } catch {
    return false;
  }
}

/** 返回模型未就绪的具体缺失原因；就绪时返回 null。与 `isModelReady` 判定口径保持一致。 */
export function modelMissingReason(
  model: Pick<ModelInfo, 'baseUrl' | 'model' | 'hasKey' | 'requiresKey'> | null | undefined,
): string | null {
  if (!model || !model.model.trim()) return '未选择模型';
  if (!model.baseUrl.trim()) return '未配置 Base URL';
  const requiresKey = model.requiresKey ?? !isLoopbackBaseUrl(model.baseUrl);
  if (requiresKey && !model.hasKey) return '未配置 API Key';
  return null;
}

/** 判断模型配置是否就绪（API 地址、模型名非空，且非本机回环时已保存 API Key）。 */
export function isModelReady(model: Pick<ModelInfo, 'baseUrl' | 'model' | 'hasKey' | 'requiresKey'>): boolean {
  return modelMissingReason(model) === null;
}

/** 当前是否允许且能够按需查阅全量项目库（已开启兜底且至少登记了 1 个本地项目）。 */
export function canFallbackProjects(
  settings: Pick<Settings, 'fallbackAllProjects'>,
  projects: readonly Pick<Project, 'id'>[],
): boolean {
  return settings.fallbackAllProjects && projects.length > 0;
}

/** 任务是否关联了至少一个当前仍存在的本地项目。 */
export function todoHasLinkedProject(
  todo: Pick<Todo, 'projectIds'>,
  projects: readonly Pick<Project, 'id'>[],
): boolean {
  return todo.projectIds.some((pid) => projects.some((p) => p.id === pid));
}

/** 与后端 service::same_api_origin 同源：比较两个 API Base URL 是否属于同一来源（协议 + 主机 + 有效端口）。 */
export function sameApiOrigin(a?: string | null, b?: string | null): boolean {
  const sa = (a ?? '').trim();
  const sb = (b ?? '').trim();
  if (!sa || !sb) return false;
  try {
    const ua = new URL(sa);
    const ub = new URL(sb);
    if (
      (ua.protocol !== 'http:' && ua.protocol !== 'https:') ||
      (ub.protocol !== 'http:' && ub.protocol !== 'https:')
    ) {
      return false;
    }
    const defaultPort = (u: URL) => u.port || (u.protocol === 'https:' ? '443' : '80');
    return (
      ua.protocol === ub.protocol &&
      ua.hostname.toLowerCase() === ub.hostname.toLowerCase() &&
      defaultPort(ua) === defaultPort(ub)
    );
  } catch {
    return false;
  }
}

export interface ProviderPreset {
  id: string;
  name: string;
  tag: string;
  baseUrl: string;
  defaultModel: string;
  placeholderModel: string;
  models: string[];
  needsKey: boolean;
  supportsThinking: boolean;
  hint: string;
}

export const PROVIDER_PRESETS: ProviderPreset[] = [
  {
    id: 'deepseek',
    name: 'DeepSeek',
    tag: '推荐',
    baseUrl: 'https://api.deepseek.com',
    defaultModel: 'deepseek-flash',
    placeholderModel: 'deepseek-flash',
    models: ['deepseek-flash', 'deepseek-v4-pro'],
    needsKey: true,
    supportsThinking: true,
    hint: '性价比高、工具调用稳定，适合高频代码定位与 SQL 提取。',
  },
  {
    id: 'glm',
    name: '智谱 GLM',
    tag: '国内直连',
    baseUrl: 'https://open.bigmodel.cn/api/paas/v4',
    defaultModel: 'glm-5.4',
    placeholderModel: 'glm-5.3-flash',
    models: ['glm-5.4', 'glm-5.3-flash', 'glm-5.3'],
    needsKey: true,
    supportsThinking: true,
    hint: '支持思考强度开关，中文业务理解与代码检索均衡。',
  },
  {
    id: 'dashscope',
    name: '阿里云百炼 (Qwen)',
    tag: '国内直连',
    baseUrl: 'https://dashscope.aliyuncs.com/compatible-mode/v1',
    defaultModel: 'qwen4-max',
    placeholderModel: 'qwen4-max',
    models: ['qwen4-max', 'qwen3.8-max', 'qwen3.7-plus'],
    needsKey: true,
    supportsThinking: true,
    hint: 'Qwen4 Max / Qwen3.8 Max 系列对 Java / TypeScript / SQL 源码解析准确。',
  },
  {
    id: 'volcengine',
    name: '火山方舟 (豆包)',
    tag: '国内直连',
    baseUrl: 'https://ark.cn-beijing.volces.com/api/v3',
    defaultModel: 'doubao-seed-evolving',
    placeholderModel: 'doubao-seed-evolving',
    models: ['doubao-seed-evolving'],
    needsKey: true,
    supportsThinking: true,
    hint: '可直接填写推理接入点 ID（ep-...）或官方模型名。',
  },
  {
    id: 'gemini',
    name: 'Google Gemini',
    tag: '长上下文',
    baseUrl: 'https://generativelanguage.googleapis.com/v1beta/openai',
    defaultModel: 'gemini-4-neon',
    placeholderModel: 'gemini-4-neon',
    models: ['gemini-4-neon', 'gemini-4-carbon', 'gemini-4-hydrogen'],
    needsKey: true,
    supportsThinking: true,
    hint: '兼容 OpenAI 接口，大上下文窗口适合跨多仓库联合分析。',
  },
  {
    id: 'openai',
    name: 'OpenAI',
    tag: '国际',
    baseUrl: 'https://api.openai.com/v1',
    defaultModel: 'gpt-6.2-sol',
    placeholderModel: 'gpt-6.2-sol',
    models: ['gpt-6.2-sol', 'gpt-6.2-astra', 'gpt-6.1-terra'],
    needsKey: true,
    supportsThinking: true,
    hint: '自动适配 reasoning_effort 与 max_completion_tokens。',
  },
  {
    id: 'ollama',
    name: 'Ollama (本机)',
    tag: '离线隐私',
    baseUrl: 'http://127.0.0.1:11434/v1',
    defaultModel: '',
    placeholderModel: 'qwen3-coder',
    models: [],
    needsKey: false,
    supportsThinking: false,
    hint: '完全本地运行，无需 API Key，内网离线环境可用。',
  },
  {
    id: 'compatible',
    name: '自定义兼容网关',
    tag: '企业内网',
    baseUrl: '',
    defaultModel: '',
    placeholderModel: 'model-id',
    models: [],
    needsKey: true,
    supportsThinking: true,
    hint: '适配 OneAPI、LiteLLM、vLLM 或公司内部 OpenAI 兼容网关。',
  },
];

export const THINKING_OPTIONS: { value: ThinkingMode; label: string }[] = [
  { value: 'default', label: '模型默认' },
  { value: 'disabled', label: '关闭思考' },
  { value: 'enabled', label: '开启思考' },
  { value: 'low', label: '轻度' },
  { value: 'medium', label: '适中' },
  { value: 'high', label: '深度' },
];

export const ACCENT_THEMES: {
  id: Accent;
  name: string;
  desc: string;
  swatch: string;
  secondary: string;
}[] = [
  { id: 'blue', name: '工程蓝', desc: '冷静克制的研发默认蓝', swatch: '#0969da', secondary: '#539ff9' },
  { id: 'amber', name: '琥珀金', desc: '温暖高亮的纸感工作台', swatch: '#d97706', secondary: '#f59e0b' },
  { id: 'slate', name: '石墨灰', desc: '极简高对比度终端风', swatch: '#334155', secondary: '#475569' },
  { id: 'rose', name: '绯红', desc: '醒目聚焦的高优警报风', swatch: '#e11d48', secondary: '#f43f5e' },
];

// 注：field 为历史键名，现覆盖字段/口径/流程等业务答疑类问题
export const INTENT_META: Record<TaskIntent, { label: string; short: string; cls: string }> = {
  bug: { label: 'Bug 排查', short: 'Bug', cls: 'intent-bug' },
  field: { label: '业务答疑', short: '答疑', cls: 'intent-field' },
  feasibility: { label: '需求评估', short: '评估', cls: 'intent-feasibility' },
  sql: { label: 'SQL 查询', short: 'SQL', cls: 'intent-sql' },
  general: { label: '其他', short: '其他', cls: 'intent-general' },
  chitchat: { label: '闲聊过滤', short: '闲聊', cls: 'intent-chitchat' },
};

export const STATUS_META: Record<TodoStatus, { label: string; tone: string }> = {
  captured: { label: '待处理', tone: 'neutral' },
  pending: { label: '待分析', tone: 'neutral' },
  detecting: { label: '分析中', tone: 'accent' },
  reviewing: { label: '待回复', tone: 'warn' },
  failed: { label: '分析失败', tone: 'danger' },
  stopped: { label: '已终止', tone: 'neutral' },
  done: { label: '已完成', tone: 'ok' },
  voided: { label: '已作废', tone: 'muted' },
  ignored: { label: '已过滤', tone: 'muted' },
};

export function formatDateTime(ms: number | null | undefined): string {
  if (!ms) return '—';
  const d = new Date(ms);
  const y = d.getFullYear();
  const m = String(d.getMonth() + 1).padStart(2, '0');
  const day = String(d.getDate()).padStart(2, '0');
  const hh = String(d.getHours()).padStart(2, '0');
  const mm = String(d.getMinutes()).padStart(2, '0');
  return `${y}-${m}-${day} ${hh}:${mm}`;
}

export function formatRelativeTime(ms: number | null | undefined, now = Date.now()): string {
  if (!ms) return '—';
  const diff = now - ms;
  if (diff >= -60_000 && diff < 60_000) return '刚刚';
  if (diff >= 60_000 && diff < 3_600_000) return `${Math.floor(diff / 60_000)} 分钟前`;
  if (diff >= 3_600_000 && diff < 86_400_000) return `${Math.floor(diff / 3_600_000)} 小时前`;
  const d = new Date(ms);
  const m = String(d.getMonth() + 1).padStart(2, '0');
  const day = String(d.getDate()).padStart(2, '0');
  const hh = String(d.getHours()).padStart(2, '0');
  const mm = String(d.getMinutes()).padStart(2, '0');
  if (d.getFullYear() !== new Date(now).getFullYear()) {
    return `${d.getFullYear()}-${m}-${day} ${hh}:${mm}`;
  }
  return `${m}-${day} ${hh}:${mm}`;
}

/**
 * 任务卡片展示与排序使用的消息时间：取触发消息及讨论时间线中最新消息的钉钉时间戳，
 * 忽略任务完成后静默挂载的收尾客套消息；避免标记完成、作废、复制或编辑草稿刷新 updatedAt
 * 后把老任务误显示为「刚刚」。
 */
export function taskMessageTime(
  todo: Pick<Todo, 'msgTime' | 'createdAt' | 'updatedAt' | 'completedAt' | 'status' | 'messages'>,
): number {
  let latest = todo.msgTime > 0 ? todo.msgTime : 0;
  const cutoff = todo.status === 'done' && todo.completedAt ? todo.completedAt : null;
  for (const m of todo.messages) {
    if (m.msgTime <= 0) continue;
    if (cutoff && m.autoMerged && m.msgTime > cutoff) continue;
    if (m.msgTime > latest) latest = m.msgTime;
  }
  return latest || todo.createdAt || todo.updatedAt;
}

export function formatTime(ms: number | null | undefined): string {
  if (!ms) return '—';
  const d = new Date(ms);
  const hh = String(d.getHours()).padStart(2, '0');
  const mm = String(d.getMinutes()).padStart(2, '0');
  const ss = String(d.getSeconds()).padStart(2, '0');
  return `${hh}:${mm}:${ss}`;
}

export function formatDuration(ms: number | null | undefined): string {
  if (!ms) return '';
  if (ms < 1000) return `${ms}ms`;
  return `${(ms / 1000).toFixed(1)}s`;
}

/**
 * 任务来源展示：群聊为「群名 · 发送人」；私聊的会话名本身就是对方姓名，
 * 再拼一次发送人会出现「张三 · 张三」，因此只显示一次。
 */
export function sourceLabel(todo: Pick<Todo, 'convType' | 'convTitle' | 'senderName'>): string {
  const conv = (todo.convTitle ?? '').trim();
  const sender = (todo.senderName ?? '').trim();
  if (todo.convType === 'single') return sender || conv;
  if (!conv) return sender;
  if (!sender || conv === sender) return conv;
  return `${conv} · ${sender}`;
}

export function triggerLabel(trigger: Trigger): string {
  switch (trigger) {
    case 'mention':
      return '@我';
    case 'mention_all':
      return '@所有人';
    case 'direct':
      return '私聊';
    case 'followup':
      return '后续追问';
    case 'group_all':
      return '群全消息';
    default:
      return trigger;
  }
}

export function isActiveStatus(status: TodoStatus): boolean {
  return (
    status === 'captured' ||
    status === 'pending' ||
    status === 'detecting' ||
    status === 'reviewing' ||
    status === 'failed' ||
    status === 'stopped'
  );
}

/** 任务是否正在排队或分析中（可被「停止分析」打断）。 */
export function isRunningStatus(status: TodoStatus): boolean {
  return status === 'pending' || status === 'detecting';
}

export type DateFilter = 'all' | 'today' | 'yesterday' | '7d' | 'custom';

export function startOfLocalDayMs(ms: number): number {
  const d = new Date(ms);
  d.setHours(0, 0, 0, 0);
  return d.getTime();
}

export function endOfLocalDayMs(ms: number): number {
  const d = new Date(ms);
  d.setHours(23, 59, 59, 999);
  return d.getTime();
}

export function formatLocalYMD(ms: number): string {
  const d = new Date(ms);
  const y = d.getFullYear();
  const m = String(d.getMonth() + 1).padStart(2, '0');
  const day = String(d.getDate()).padStart(2, '0');
  return `${y}-${m}-${day}`;
}

export function parseLocalYMDStart(ymd: string): number | null {
  const match = /^(\d{4})-(\d{2})-(\d{2})$/.exec(ymd.trim());
  if (!match) return null;
  const y = Number(match[1]);
  const m = Number(match[2]);
  const day = Number(match[3]);
  const d = new Date(y, m - 1, day, 0, 0, 0, 0);
  if (d.getFullYear() !== y || d.getMonth() !== m - 1 || d.getDate() !== day) return null;
  return d.getTime();
}

export function parseLocalYMDEnd(ymd: string): number | null {
  const match = /^(\d{4})-(\d{2})-(\d{2})$/.exec(ymd.trim());
  if (!match) return null;
  const y = Number(match[1]);
  const m = Number(match[2]);
  const day = Number(match[3]);
  const d = new Date(y, m - 1, day, 23, 59, 59, 999);
  if (d.getFullYear() !== y || d.getMonth() !== m - 1 || d.getDate() !== day) return null;
  return d.getTime();
}

/**
 * 日期筛选与按天分组的时间口径：
 * - 已完成列表优先按完成时间（completedAt），确保「昨天收到、今天完成」归入今天；
 * - 其他列表按最新消息时间（taskMessageTime）。
 */
export function taskFilterTime(
  todo: Pick<Todo, 'msgTime' | 'createdAt' | 'updatedAt' | 'completedAt' | 'status' | 'messages'>,
  byCompleted: boolean,
): number {
  if (byCompleted && todo.completedAt && todo.completedAt > 0) {
    return todo.completedAt;
  }
  return taskMessageTime(todo);
}

export function matchDateFilter(
  ts: number,
  filter: DateFilter,
  customStart: string,
  customEnd: string,
  nowMs = Date.now(),
): boolean {
  if (filter === 'all') return true;
  if (!Number.isFinite(ts) || ts <= 0) return false;
  const todayStart = startOfLocalDayMs(nowMs);
  const todayEnd = endOfLocalDayMs(nowMs);
  if (filter === 'today') return ts >= todayStart && ts <= todayEnd;
  if (filter === 'yesterday') {
    const yesterday = new Date(nowMs);
    yesterday.setDate(yesterday.getDate() - 1);
    const yStart = startOfLocalDayMs(yesterday.getTime());
    const yEnd = endOfLocalDayMs(yesterday.getTime());
    return ts >= yStart && ts <= yEnd;
  }
  if (filter === '7d') {
    const start7 = new Date(nowMs);
    start7.setDate(start7.getDate() - 6);
    return ts >= startOfLocalDayMs(start7.getTime()) && ts <= todayEnd;
  }
  if (filter === 'custom') {
    const sStart = parseLocalYMDStart(customStart);
    const eStart = parseLocalYMDStart(customEnd);
    if (sStart !== null && eStart !== null) {
      const [loYmd, hiYmd] = sStart <= eStart ? [customStart, customEnd] : [customEnd, customStart];
      const lo = parseLocalYMDStart(loYmd)!;
      const hi = parseLocalYMDEnd(hiYmd)!;
      return ts >= lo && ts <= hi;
    }
    if (sStart !== null && ts < sStart) return false;
    const eEnd = parseLocalYMDEnd(customEnd);
    if (eEnd !== null && ts > eEnd) return false;
    return true;
  }
  return true;
}

const WEEKDAY_LABELS = ['周日', '周一', '周二', '周三', '周四', '周五', '周六'] as const;

export function formatDayGroupLabel(ymd: string, nowMs = Date.now()): { title: string; sub: string } {
  const todayStr = formatLocalYMD(nowMs);
  const yest = new Date(nowMs);
  yest.setDate(yest.getDate() - 1);
  const yesterdayStr = formatLocalYMD(yest.getTime());
  const parts = ymd.split('-');
  if (parts.length !== 3) return { title: ymd, sub: '' };
  const year = Number(parts[0]);
  const month = Number(parts[1]);
  const day = Number(parts[2]);
  const md = `${month}月${day}日`;
  if (ymd === todayStr) return { title: '今天', sub: md };
  if (ymd === yesterdayStr) return { title: '昨天', sub: md };
  const parsed = parseLocalYMDStart(ymd);
  const weekday = parsed !== null ? WEEKDAY_LABELS[new Date(parsed).getDay()] : '';
  if (year !== new Date(nowMs).getFullYear()) return { title: `${year}年${md}`, sub: weekday };
  return { title: md, sub: weekday };
}

/** 极简任务清单 Markdown 导出：仅包含任务标题与 AI 建议回复。 */
export function formatTaskExportMarkdown(
  todos: Pick<Todo, 'title' | 'content' | 'replyDraft' | 'status'>[],
  headingTitle: string,
): string {
  const safeHeading = headingTitle.replace(/\s+/g, ' ').trim() || '任务清单';
  const lines: string[] = [`# ${safeHeading}（${todos.length} 条）`, ''];
  todos.forEach((todo, idx) => {
    const rawTitle = (todo.title.trim() || todo.content.trim() || '未命名任务').replace(/\s+/g, ' ');
    const reply = (todo.replyDraft ?? '').replace(/\r\n?/g, '\n').trim();
    lines.push(`## ${idx + 1}. ${rawTitle}`);
    lines.push(reply || (isRunningStatus(todo.status) ? '（AI 正在分析中，暂无建议回复）' : '（暂无建议回复）'));
    lines.push('');
  });
  return `${lines.join('\n').trim()}\n`;
}

/** 浏览器预览模式下触发 `.md` 下载，延后回收 Object URL 避免部分 WebKit/Firefox 中断下载。 */
export function downloadMarkdownFile(filename: string, content: string): void {
  const blob = new Blob([content], { type: 'text/markdown;charset=utf-8' });
  const url = URL.createObjectURL(blob);
  const a = document.createElement('a');
  a.href = url;
  a.download = filename;
  document.body.appendChild(a);
  a.click();
  a.remove();
  window.setTimeout(() => URL.revokeObjectURL(url), 1000);
}

export function presetById(id: string): ProviderPreset {
  return (
    PROVIDER_PRESETS.find((p) => p.id === id) ??
    PROVIDER_PRESETS.find((p) => p.id === 'compatible') ??
    PROVIDER_PRESETS[PROVIDER_PRESETS.length - 1]
  );
}
