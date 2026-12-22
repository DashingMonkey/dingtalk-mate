export interface NormalizedUsage {
  inputTokens: number;
  outputTokens: number;
  totalTokens: number;
  cachedInputTokens?: number;
  reasoningTokens?: number;
}

export interface UsageBarSegments {
  uncachedInputPct: number;
  cachedInputPct: number;
  outputPct: number;
  unsplitPct: number;
}

function asRecord(value: unknown): Record<string, unknown> | null {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return null;
  return value as Record<string, unknown>;
}

function nonNegativeInt(value: unknown): number | undefined {
  if (typeof value !== 'number' || !Number.isFinite(value) || value < 0) return undefined;
  return Math.round(value);
}

function pickNumber(obj: Record<string, unknown>, keys: readonly string[]): number | undefined {
  for (const key of keys) {
    const num = nonNegativeInt(obj[key]);
    if (num !== undefined) return num;
  }
  return undefined;
}

/**
 * 归一化 OpenAI 兼容 `/chat/completions` 接口及常见兼容网关返回的 token 用量结构（移植自 Collate）：
 * - 兼容 prompt/completion、input/output 及驼峰字段；
 * - 提取可选的缓存命中（cached_tokens / prompt_cache_hit_tokens）与推理思考（reasoning_tokens）明细；
 * - 若未返回任何有效正数用量，返回 null，避免界面出现误导性的 "0 tokens"。
 */
export function normalizeUsage(raw: unknown): NormalizedUsage | null {
  const rec = asRecord(raw);
  if (!rec) return null;

  const rawInput = pickNumber(rec, ['prompt_tokens', 'input_tokens', 'inputTokens']);
  const rawOutput = pickNumber(rec, ['completion_tokens', 'output_tokens', 'outputTokens']);
  const rawTotal = pickNumber(rec, ['total_tokens', 'totalTokens']);

  const inputTokens = rawInput ?? 0;
  const outputTokens = rawOutput ?? 0;
  const summed = inputTokens + outputTokens;
  const totalTokens = rawTotal && rawTotal > 0 ? Math.max(rawTotal, summed) : summed;

  if (totalTokens <= 0) return null;

  const promptDetails = asRecord(rec.prompt_tokens_details) ?? asRecord(rec.input_tokens_details);
  const completionDetails = asRecord(rec.completion_tokens_details) ?? asRecord(rec.output_tokens_details);

  const rawCached =
    (promptDetails ? pickNumber(promptDetails, ['cached_tokens', 'cachedTokens']) : undefined) ??
    pickNumber(rec, ['prompt_cache_hit_tokens', 'cache_read_input_tokens', 'cached_tokens', 'cachedInputTokens']);
  const rawReasoning =
    (completionDetails ? pickNumber(completionDetails, ['reasoning_tokens', 'reasoningTokens']) : undefined) ??
    pickNumber(rec, ['reasoning_tokens', 'reasoningTokens']);

  const cachedInputTokens =
    rawCached && rawCached > 0 ? (inputTokens > 0 ? Math.min(rawCached, inputTokens) : rawCached) : undefined;
  const reasoningTokens =
    rawReasoning && rawReasoning > 0
      ? outputTokens > 0
        ? Math.min(rawReasoning, outputTokens)
        : rawReasoning
      : undefined;

  return {
    inputTokens,
    outputTokens,
    totalTokens,
    ...(cachedInputTokens !== undefined ? { cachedInputTokens } : {}),
    ...(reasoningTokens !== undefined ? { reasoningTokens } : {}),
  };
}

/** 紧凑格式化 token 数量（如 842 / 18.4k / 142k / 1.25M），避免出现 1000k 等临界毛刺。 */
export function formatTokenCompact(count: number): string {
  if (!Number.isFinite(count) || count <= 0) return '0';
  const rounded = Math.round(count);
  if (rounded < 1_000) return String(rounded);
  if (rounded < 999_500) {
    if (rounded < 99_950) {
      const k = (rounded / 1_000).toFixed(1).replace(/\.0$/, '');
      return `${k}k`;
    }
    return `${Math.round(rounded / 1_000)}k`;
  }
  const m = rounded / 1_000_000;
  const text = (m < 10 ? m.toFixed(2) : m.toFixed(1)).replace(/\.?0+$/, '');
  return `${text}M`;
}

/** 精确千分位格式化 token 数量，使用固定分隔符避免跨平台区域差异。 */
export function formatTokenExact(count: number): string {
  if (!Number.isFinite(count) || count <= 0) return '0';
  return Math.round(count).toLocaleString('en-US');
}

/** 生成用于原生 title 提示的单行用量摘要。 */
export function formatUsageSummaryTitle(usage: NormalizedUsage, toolCalls?: number): string {
  const parts: string[] = [];
  if (usage.inputTokens > 0 || usage.outputTokens > 0) {
    const input = formatTokenExact(usage.inputTokens);
    const output = formatTokenExact(usage.outputTokens);
    const inputDetail = usage.cachedInputTokens
      ? `输入 ${input}（含缓存 ${formatTokenExact(usage.cachedInputTokens)}）`
      : `输入 ${input}`;
    const outputDetail = usage.reasoningTokens
      ? `输出 ${output}（含推理 ${formatTokenExact(usage.reasoningTokens)}）`
      : `输出 ${output}`;
    parts.push(inputDetail, outputDetail);
    const unsplit = Math.max(0, usage.totalTokens - (usage.inputTokens + usage.outputTokens));
    if (unsplit > 0) {
      parts.push(`未拆分 ${formatTokenExact(unsplit)}`);
    }
  }
  parts.push(`合计 ${formatTokenExact(usage.totalTokens)} tokens`);
  if (toolCalls && toolCalls > 0) {
    parts.push(`${toolCalls} 次工具调用`);
  }
  return parts.join(' · ');
}

/** 计算输入（未缓存 / 缓存命中）、输出与可选未拆分差额在堆叠进度条中的占比；无输入输出拆分时返回 null。 */
export function usageBarSegments(usage: NormalizedUsage): UsageBarSegments | null {
  const splitSum = usage.inputTokens + usage.outputTokens;
  if (splitSum <= 0) return null;
  const base = Math.max(usage.totalTokens, splitSum);
  const cached = Math.min(usage.cachedInputTokens ?? 0, usage.inputTokens);
  const uncachedInput = Math.max(0, usage.inputTokens - cached);
  const unsplit = Math.max(0, base - splitSum);
  return {
    uncachedInputPct: (uncachedInput / base) * 100,
    cachedInputPct: (cached / base) * 100,
    outputPct: (usage.outputTokens / base) * 100,
    unsplitPct: (unsplit / base) * 100,
  };
}
