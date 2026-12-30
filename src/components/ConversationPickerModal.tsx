import { useCallback, useDeferredValue, useEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import PinyinMatch from 'pinyin-match';
import { ArrowDownAZ, Check, Clock, Search, User, Users, X } from 'lucide-react';
import type { Binding, BindingKind, ConversationInfo, Project } from '../../shared/api';
import { ScrollArea } from './ScrollArea';
import { Segmented } from './Segmented';

type DaysFilter = '7' | '30' | 'all';
type SortMode = 'recent' | 'name';

const ROW_HEIGHT = 40;
const OVERSCAN = 6;
const DAY_MS = 86_400_000;
/** 限制进入 pinyin-match 的单 token 最大 ASCII 字母长度，防止歧义长串触发指数级回溯。 */
const MAX_PINYIN_ASCII_LEN = 14;
/** 单 token 拼音匹配软预算（毫秒），极端输入下提前退化为子串匹配以保证不卡主线程。 */
const PINYIN_TOKEN_BUDGET_MS = 80;

export function conversationSource(c: ConversationInfo): string {
  return c.source?.trim() || 'dingtalk:main';
}

export function conversationOptionKey(c: ConversationInfo): string {
  return `${conversationSource(c)}::${c.cid}`;
}

function bindingLookupKey(source: string, kind: BindingKind, targetId: string): string {
  return `${source}::${kind}::${targetId}`;
}

function formatCompactActivityTime(ms: number, now: number): string {
  if (!ms || ms <= 0) return '';
  const diff = Math.max(0, now - ms);
  if (diff < 60_000) return '刚刚';
  if (diff < 3_600_000) return `${Math.floor(diff / 60_000)}分钟前`;
  if (diff < DAY_MS) return `${Math.floor(diff / 3_600_000)}小时前`;
  const days = Math.floor(diff / DAY_MS);
  if (days < 30) return `${days}天前`;
  const d = new Date(ms);
  const y = d.getFullYear();
  const m = String(d.getMonth() + 1).padStart(2, '0');
  const day = String(d.getDate()).padStart(2, '0');
  return `${y}-${m}-${day}`;
}

function shouldUsePinyinMatch(token: string): boolean {
  let asciiLetters = 0;
  for (let i = 0; i < token.length; i += 1) {
    const code = token.charCodeAt(i);
    if ((code >= 65 && code <= 90) || (code >= 97 && code <= 122)) {
      asciiLetters += 1;
      if (asciiLetters > MAX_PINYIN_ASCII_LEN) return false;
    }
  }
  return asciiLetters > 0;
}

function fastSubstringMatches(c: ConversationInfo, lowerToken: string): boolean {
  if (c.title.toLowerCase().includes(lowerToken)) return true;
  if (c.type === 'single' && c.nickName && c.nickName.toLowerCase().includes(lowerToken)) return true;
  if (c.cid.toLowerCase().includes(lowerToken)) return true;
  if (c.otherUid && c.otherUid.toLowerCase().includes(lowerToken)) return true;
  return false;
}

/**
 * 将 `pinyin-match` 基于 NFD 去重音归一化后的下标映射回原字符串 UTF-16 下标，
 * 避免含组合变音符、日文浊音或韩文字符的会话名/昵称高亮错位。
 */
function mapNormalizedRangeToOriginal(text: string, normStart: number, normEnd: number): [number, number] | null {
  const normalized = text.normalize('NFD').replace(/[\u0300-\u036f]/g, '');
  if (normalized === text) {
    const s = Math.max(0, Math.min(text.length - 1, normStart));
    const e = Math.max(s, Math.min(text.length - 1, normEnd));
    return [s, e];
  }

  const startMap: number[] = [];
  const endMap: number[] = [];
  for (let i = 0; i < text.length; ) {
    const cp = text.codePointAt(i);
    if (cp === undefined) break;
    const ch = String.fromCodePoint(cp);
    const step = ch.length;
    const normCh = ch.normalize('NFD').replace(/[\u0300-\u036f]/g, '');
    for (let k = 0; k < normCh.length; k += 1) {
      startMap.push(i);
      endMap.push(i + step - 1);
    }
    i += step;
  }
  if (startMap.length === 0) return null;
  const clampedStart = Math.max(0, Math.min(startMap.length - 1, normStart));
  const clampedEnd = Math.max(clampedStart, Math.min(endMap.length - 1, normEnd));
  return [startMap[clampedStart], endMap[clampedEnd]];
}

function renderHighlighted(text: string, tokens: string[]): ReactNode {
  if (!text || tokens.length === 0) return text;
  const lowerText = text.toLowerCase();
  const ranges: Array<[number, number]> = [];
  for (const token of tokens) {
    if (!token) continue;
    const directIdx = lowerText.indexOf(token.toLowerCase());
    if (directIdx >= 0) {
      ranges.push([directIdx, directIdx + token.length - 1]);
      continue;
    }
    if (shouldUsePinyinMatch(token)) {
      const hit = PinyinMatch.match(text, token);
      if (hit) {
        const mapped = mapNormalizedRangeToOriginal(text, hit[0], hit[1]);
        if (mapped) ranges.push(mapped);
      }
    }
  }
  if (ranges.length === 0) return text;
  ranges.sort((a, b) => a[0] - b[0] || a[1] - b[1]);
  const merged: Array<[number, number]> = [];
  for (const [start, end] of ranges) {
    const prev = merged[merged.length - 1];
    if (prev && start <= prev[1] + 1) {
      prev[1] = Math.max(prev[1], end);
    } else {
      merged.push([start, end]);
    }
  }

  const nodes: ReactNode[] = [];
  let cursor = 0;
  for (let i = 0; i < merged.length; i += 1) {
    const [start, end] = merged[i];
    if (start > cursor) nodes.push(text.slice(cursor, start));
    nodes.push(
      <mark key={`${start}-${end}-${i}`} className="conv-picker-hl">
        {text.slice(start, end + 1)}
      </mark>,
    );
    cursor = end + 1;
  }
  if (cursor < text.length) nodes.push(text.slice(cursor));
  return nodes;
}

export interface ConversationPickerModalProps {
  open: boolean;
  initialKind: BindingKind;
  conversations: ConversationInfo[];
  bindings: Binding[];
  projects: Project[];
  allowBatch?: boolean;
  initialBatchMode?: boolean;
  initialSelectedKeys?: string[];
  confirmLabel?: string;
  onClose: () => void;
  onConfirm: (selected: ConversationInfo[]) => void;
  onManualFallback?: (kind: BindingKind) => void;
}

export function ConversationPickerModal({
  open,
  initialKind,
  conversations,
  bindings,
  projects,
  allowBatch = true,
  initialBatchMode = false,
  initialSelectedKeys,
  confirmLabel = '下一步：选择项目',
  onClose,
  onConfirm,
  onManualFallback,
}: ConversationPickerModalProps) {
  const [kind, setKind] = useState<BindingKind>(initialKind);
  const [query, setQuery] = useState('');
  const deferredQuery = useDeferredValue(query);
  const [days, setDays] = useState<DaysFilter>('30');
  const [sortMode, setSortMode] = useState<SortMode>('recent');
  const [hideBound, setHideBound] = useState(false);
  const [batchMode, setBatchMode] = useState(false);
  const [selectedKeys, setSelectedKeys] = useState<Set<string>>(() => new Set());
  const [activeIndex, setActiveIndex] = useState(0);
  const [scrollTop, setScrollTop] = useState(0);
  const [viewportHeight, setViewportHeight] = useState(400);
  const [openedAt, setOpenedAt] = useState(() => Date.now());

  const searchInputRef = useRef<HTMLInputElement>(null);
  const viewportRef = useRef<HTMLElement | null>(null);
  const conversationsRef = useRef(conversations);
  conversationsRef.current = conversations;
  const initialSelectedKeysRef = useRef(initialSelectedKeys);
  initialSelectedKeysRef.current = initialSelectedKeys;
  const wasOpenRef = useRef(false);

  const projectMap = useMemo(() => new Map(projects.map((p) => [p.id, p])), [projects]);

  const { groupCount, directCount, convByKey } = useMemo(() => {
    let groups = 0;
    let directs = 0;
    const map = new Map<string, ConversationInfo>();
    for (const c of conversations) {
      map.set(conversationOptionKey(c), c);
      if (c.type === 'group') groups += 1;
      else directs += 1;
    }
    return { groupCount: groups, directCount: directs, convByKey: map };
  }, [conversations]);

  // O(C + B) 索引：先按 (source, kind, targetId) 建表再查每个会话是否已绑定
  const boundByConvKey = useMemo(() => {
    const bindingIndex = new Map<string, Binding>();
    for (const b of bindings) {
      const tid = b.targetId.trim();
      if (!tid) continue;
      const src = b.source?.trim() || 'dingtalk:main';
      bindingIndex.set(bindingLookupKey(src, b.kind, tid), b);
    }

    const map = new Map<string, Binding>();
    for (const c of conversations) {
      const src = conversationSource(c);
      const bKind: BindingKind = c.type === 'group' ? 'group' : 'direct';
      const byCid = bindingIndex.get(bindingLookupKey(src, bKind, c.cid));
      if (byCid) {
        map.set(conversationOptionKey(c), byCid);
        continue;
      }
      if (c.type === 'single' && c.otherUid.trim()) {
        const byUid = bindingIndex.get(bindingLookupKey(src, bKind, c.otherUid.trim()));
        if (byUid) map.set(conversationOptionKey(c), byUid);
      }
    }
    return map;
  }, [conversations, bindings]);

  // 过滤掉后台轮询可能已移除的失效勾选 key
  const validSelectedKeys = useMemo(() => {
    const next = new Set<string>();
    for (const k of selectedKeys) {
      if (convByKey.has(k)) next.add(k);
    }
    return next;
  }, [selectedKeys, convByKey]);

  // 仅在弹窗从关闭变为打开时初始化默认状态，避免后台轮询刷新打断用户输入与勾选
  useEffect(() => {
    if (!open) {
      wasOpenRef.current = false;
      return;
    }
    if (wasOpenRef.current) return;
    wasOpenRef.current = true;

    const now = Date.now();
    setOpenedAt(now);
    setKind(initialKind);
    setQuery('');
    const initKeys = initialSelectedKeysRef.current;
    setSelectedKeys(initKeys && initKeys.length > 0 ? new Set(initKeys) : new Set());
    setActiveIndex(0);
    setScrollTop(0);
    setBatchMode(allowBatch ? initialBatchMode : false);

    const expectedType = initialKind === 'group' ? 'group' : 'single';
    const cutoff30 = now - 30 * DAY_MS;
    const hasRecent = conversationsRef.current.some((c) => c.type === expectedType && c.lastModify >= cutoff30);
    setDays(hasRecent ? '30' : 'all');

    const raf = window.requestAnimationFrame(() => {
      if (viewportRef.current) {
        viewportRef.current.scrollTop = 0;
        const h = viewportRef.current.clientHeight;
        if (h > 0) setViewportHeight(h);
      }
      searchInputRef.current?.focus();
    });
    return () => window.cancelAnimationFrame(raf);
  }, [open, initialKind, allowBatch, initialBatchMode]);

  const tokens = useMemo(() => deferredQuery.trim().split(/\s+/).filter(Boolean), [deferredQuery]);

  const { filtered, allTimeMatchCount } = useMemo(() => {
    const expectedType = kind === 'group' ? 'group' : 'single';
    const cutoff = days === 'all' ? 0 : openedAt - Number(days) * DAY_MS;

    let candidates: ConversationInfo[] = [];
    for (const c of conversations) {
      if (c.type !== expectedType) continue;
      if (hideBound && boundByConvKey.has(conversationOptionKey(c))) continue;
      candidates.push(c);
    }

    // 按 token 外层依次收窄候选集，使每个 token 完整命中 pinyin-match 的单槽缓存
    for (const token of tokens) {
      if (candidates.length === 0) break;
      const lower = token.toLowerCase();
      const allowPinyin = shouldUsePinyinMatch(token);
      const deadline = allowPinyin ? performance.now() + PINYIN_TOKEN_BUDGET_MS : 0;
      let pinyinBudgetExhausted = false;
      const next: ConversationInfo[] = [];

      for (let i = 0; i < candidates.length; i += 1) {
        const c = candidates[i];
        if (fastSubstringMatches(c, lower)) {
          next.push(c);
          continue;
        }
        if (!allowPinyin || pinyinBudgetExhausted) continue;
        if ((i & 63) === 63 && performance.now() > deadline) {
          pinyinBudgetExhausted = true;
          continue;
        }
        if (
          PinyinMatch.match(c.title, token) ||
          (c.type === 'single' && Boolean(c.nickName) && PinyinMatch.match(c.nickName!, token))
        ) {
          next.push(c);
        }
      }
      candidates = next;
    }

    const allTimeMatches = candidates.length;
    const list = cutoff > 0 ? candidates.filter((c) => c.lastModify >= cutoff) : candidates;

    if (sortMode === 'recent') {
      list.sort((a, b) => {
        if (b.lastModify !== a.lastModify) return b.lastModify - a.lastModify;
        return a.title.localeCompare(b.title, 'zh-CN');
      });
    } else {
      list.sort((a, b) => a.title.localeCompare(b.title, 'zh-CN'));
    }

    return { filtered: list, allTimeMatchCount: allTimeMatches };
  }, [conversations, kind, tokens, hideBound, boundByConvKey, days, openedAt, sortMode]);

  const hasRows = filtered.length > 0;

  // 监听虚拟滚动视口高度变化（从空态恢复有数据时也重新绑定 ResizeObserver）
  useEffect(() => {
    if (!open || !hasRows) return;
    const el = viewportRef.current;
    if (!el) return;
    const updateHeight = () => {
      if (el.clientHeight > 0) setViewportHeight(el.clientHeight);
    };
    updateHeight();
    if (typeof ResizeObserver !== 'function') return;
    const ro = new ResizeObserver(updateHeight);
    ro.observe(el);
    return () => ro.disconnect();
  }, [open, hasRows]);

  // 筛选条件变化时回到顶部并重置高亮行
  useEffect(() => {
    if (!open) return;
    if (viewportRef.current) viewportRef.current.scrollTop = 0;
    setScrollTop(0);
    setActiveIndex(0);
  }, [open, kind, deferredQuery, days, sortMode, hideBound]);

  // 后台轮询导致 filtered 收缩时，钳制 activeIndex 与 scrollTop，杜绝越界崩溃与短暂空白窗口
  useEffect(() => {
    if (!open) return;
    setActiveIndex((prev) => (filtered.length === 0 ? 0 : Math.min(prev, filtered.length - 1)));
    const maxTop = Math.max(0, filtered.length * ROW_HEIGHT - viewportHeight);
    setScrollTop((prev) => {
      if (prev <= maxTop) return prev;
      if (viewportRef.current) viewportRef.current.scrollTop = maxTop;
      return maxTop;
    });
  }, [open, filtered.length, viewportHeight]);

  const safeActiveIndex = filtered.length > 0 ? Math.min(activeIndex, filtered.length - 1) : 0;

  const ensureIndexVisible = useCallback(
    (idx: number) => {
      const el = viewportRef.current;
      if (!el) return;
      const top = idx * ROW_HEIGHT;
      const bottom = top + ROW_HEIGHT;
      const viewTop = el.scrollTop;
      const viewH = el.clientHeight || viewportHeight;
      if (top < viewTop) {
        el.scrollTop = top;
        setScrollTop(top);
      } else if (bottom > viewTop + viewH) {
        const nextTop = bottom - viewH;
        el.scrollTop = nextTop;
        setScrollTop(nextTop);
      }
    },
    [viewportHeight],
  );

  const confirmKeys = useCallback(
    (keys: Set<string>) => {
      const picked: ConversationInfo[] = [];
      for (const k of keys) {
        const item = convByKey.get(k);
        if (item) picked.push(item);
      }
      if (picked.length > 0) onConfirm(picked);
    },
    [convByKey, onConfirm],
  );

  const handleConfirmClick = useCallback(() => {
    confirmKeys(validSelectedKeys);
  }, [confirmKeys, validSelectedKeys]);

  // 键盘导航：IME 优先保护、上下键移动、回车选中/勾选、Esc 关闭
  useEffect(() => {
    if (!open) return;
    const onKeyDown = (e: KeyboardEvent) => {
      // 兼容中文输入法（含 macOS WKWebView 上屏 keyCode 229），组合输入期间不拦截 Esc/Enter
      if (e.isComposing || e.keyCode === 229) return;

      if (e.key === 'Escape') {
        e.preventDefault();
        e.stopPropagation();
        onClose();
        return;
      }

      const len = filtered.length;
      if (len === 0) return;

      if (e.key === 'ArrowDown') {
        e.preventDefault();
        const nextIdx =
          !batchMode && validSelectedKeys.size === 0 && safeActiveIndex === 0
            ? 0
            : Math.min(len - 1, safeActiveIndex + 1);
        const item = filtered[nextIdx];
        if (!item) return;
        setActiveIndex(nextIdx);
        if (!batchMode) {
          setSelectedKeys(new Set([conversationOptionKey(item)]));
        }
        ensureIndexVisible(nextIdx);
        return;
      }

      if (e.key === 'ArrowUp') {
        e.preventDefault();
        const nextIdx = Math.max(0, safeActiveIndex - 1);
        const item = filtered[nextIdx];
        if (!item) return;
        setActiveIndex(nextIdx);
        if (!batchMode) {
          setSelectedKeys(new Set([conversationOptionKey(item)]));
        }
        ensureIndexVisible(nextIdx);
        return;
      }

      if (e.key === 'Enter') {
        const target = e.target as HTMLElement | null;
        if (target) {
          if (target.tagName === 'BUTTON') return;
          if (target.tagName === 'INPUT' && (target as HTMLInputElement).type === 'checkbox') return;
        }
        e.preventDefault();
        const current = filtered[safeActiveIndex];
        if (!current) return;
        if (batchMode) {
          if (e.metaKey || e.ctrlKey) {
            if (validSelectedKeys.size > 0) confirmKeys(validSelectedKeys);
            return;
          }
          const curKey = conversationOptionKey(current);
          setSelectedKeys((prev) => {
            const next = new Set(prev);
            if (next.has(curKey)) next.delete(curKey);
            else next.add(curKey);
            return next;
          });
        } else {
          confirmKeys(new Set([conversationOptionKey(current)]));
        }
      }
    };
    document.addEventListener('keydown', onKeyDown, true);
    return () => document.removeEventListener('keydown', onKeyDown, true);
  }, [open, filtered, safeActiveIndex, batchMode, validSelectedKeys, confirmKeys, ensureIndexVisible, onClose]);

  if (!open) return null;

  const isGroup = kind === 'group';
  const totalInKind = isGroup ? groupCount : directCount;
  const maxScrollTop = Math.max(0, filtered.length * ROW_HEIGHT - viewportHeight);
  const safeScrollTop = Math.min(scrollTop, maxScrollTop);
  const startIdx = Math.max(0, Math.floor(safeScrollTop / ROW_HEIGHT) - OVERSCAN);
  const endIdx = Math.min(filtered.length - 1, Math.ceil((safeScrollTop + viewportHeight) / ROW_HEIGHT) + OVERSCAN);
  const visibleSlice = filtered.length > 0 && startIdx <= endIdx ? filtered.slice(startIdx, endIdx + 1) : [];

  const handleKindSwitch = (nextKind: BindingKind) => {
    if (nextKind === kind) return;
    setKind(nextKind);
    if (!batchMode) setSelectedKeys(new Set());
    const expectedType = nextKind === 'group' ? 'group' : 'single';
    if (days !== 'all') {
      const cutoff = openedAt - Number(days) * DAY_MS;
      const hasAnyInRange = conversations.some((c) => c.type === expectedType && c.lastModify >= cutoff);
      if (!hasAnyInRange) setDays('all');
    }
    searchInputRef.current?.focus();
  };

  const handleToggleBatch = (checked: boolean) => {
    setBatchMode(checked);
    if (!checked && validSelectedKeys.size > 1) {
      const first = validSelectedKeys.values().next().value;
      setSelectedKeys(first ? new Set([first]) : new Set());
    }
  };

  const handleRowClick = (c: ConversationInfo, index: number) => {
    const key = conversationOptionKey(c);
    setActiveIndex(index);
    if (batchMode) {
      setSelectedKeys((prev) => {
        const next = new Set(prev);
        if (next.has(key)) next.delete(key);
        else next.add(key);
        return next;
      });
    } else {
      setSelectedKeys(new Set([key]));
    }
  };

  const handleRowDoubleClick = (c: ConversationInfo) => {
    if (batchMode) return;
    confirmKeys(new Set([conversationOptionKey(c)]));
  };

  const selectedCount = validSelectedKeys.size;
  const daysLabel = days === 'all' ? '全部时间' : `近 ${days} 天`;

  return (
    <div className="modal-backdrop conv-picker-backdrop" onMouseDown={onClose}>
      <div
        className="modal conv-picker-modal"
        role="dialog"
        aria-modal="true"
        aria-label={isGroup ? '选择群聊' : '选择单聊'}
        onMouseDown={(e) => e.stopPropagation()}
      >
        {/* 顶栏：群聊 / 单聊一键切换 + 触发说明 */}
        <div className="modal-head conv-picker-head">
          <div className="conv-picker-head-left">
            <Segmented<BindingKind>
              value={kind}
              onChange={handleKindSwitch}
              options={[
                { value: 'group', label: '群聊', count: groupCount },
                { value: 'direct', label: '单聊', count: directCount },
              ]}
            />
            <span className="conv-picker-trigger-hint">{isGroup ? '@我时触发分析' : '发消息即触发分析'}</span>
          </div>
          <button type="button" className="win-btn" aria-label="关闭会话选择器" onClick={onClose}>
            <X size={15} />
          </button>
        </div>

        {/* 搜索框 + 筛选工具条 */}
        <div className="conv-picker-toolbar">
          <div className="conv-picker-search-wrap">
            <Search size={14} className="conv-picker-search-icon" />
            <input
              ref={searchInputRef}
              className="input conv-picker-search-input"
              value={query}
              onChange={(e) => setQuery(e.target.value)}
              placeholder={
                isGroup ? '搜索群名、拼音/首字母（如 hdjf）或空格多词...' : '搜索联系人姓名、昵称/花名或拼音/首字母...'
              }
            />
            {query.trim() && (
              <button
                type="button"
                className="btn sm ghost conv-picker-clear-btn"
                onClick={() => {
                  setQuery('');
                  searchInputRef.current?.focus();
                }}
              >
                清空
              </button>
            )}
          </div>

          <div className="conv-picker-filter-row">
            <div className="conv-picker-filter-left">
              <Segmented<DaysFilter>
                value={days}
                onChange={setDays}
                options={[
                  { value: '7', label: '近7天' },
                  { value: '30', label: '近30天' },
                  { value: 'all', label: '全部时间' },
                ]}
              />
              <button
                type="button"
                className="btn sm"
                onClick={() => setSortMode((m) => (m === 'recent' ? 'name' : 'recent'))}
                title={
                  sortMode === 'recent'
                    ? '当前按最近活跃时间倒序，点击切换按名称排序'
                    : '当前按名称排序，点击切换按最近活跃排序'
                }
              >
                {sortMode === 'recent' ? <Clock size={12} /> : <ArrowDownAZ size={12} />}
                <span>{sortMode === 'recent' ? '最近活跃' : '按名称'}</span>
              </button>
              <label className="conv-picker-chip-check">
                <input type="checkbox" checked={hideBound} onChange={(e) => setHideBound(e.target.checked)} />
                <span>隐藏已关联</span>
              </label>
            </div>

            {allowBatch && (
              <label className="conv-picker-chip-check" title="开启后可一次勾选多个会话批量绑定同一批项目">
                <input type="checkbox" checked={batchMode} onChange={(e) => handleToggleBatch(e.target.checked)} />
                <span>批量多选</span>
              </label>
            )}
          </div>

          <div className="conv-picker-stats-row">
            <span>
              显示 <strong className="conv-picker-stats-num">{filtered.length}</strong> / {totalInKind} 个
              {isGroup ? '群聊' : '单聊'}（{daysLabel}）
            </span>
            <span className="conv-picker-kbd-hints">
              {batchMode ? '↑↓ 移动 · Enter 勾选 · Esc 关闭' : '↑↓ 移动 · Enter 选中 · Esc 关闭'}
            </span>
          </div>
        </div>

        {/* 虚拟滚动列表主体 + 舒适宽热区滚动条 */}
        <div className="conv-picker-body">
          {filtered.length === 0 ? (
            <div className="conv-picker-empty">
              {days !== 'all' && allTimeMatchCount > 0 ? (
                <>
                  <div className="conv-picker-empty-title">近 {days} 天内未找到匹配会话</div>
                  <div className="conv-picker-empty-desc">
                    在「全部时间」历史记录中找到了 {allTimeMatchCount} 个匹配会话。
                  </div>
                  <button type="button" className="btn primary" onClick={() => setDays('all')}>
                    切换到「全部时间」查看 ({allTimeMatchCount})
                  </button>
                </>
              ) : (
                <>
                  <div className="conv-picker-empty-title">没有符合条件的会话</div>
                  <div className="conv-picker-empty-desc">
                    试试缩短关键词、改搜拼音首字母，或放宽时间与已关联筛选条件。
                  </div>
                  {(query.trim() || days !== 'all' || hideBound) && (
                    <button
                      type="button"
                      className="btn"
                      onClick={() => {
                        setQuery('');
                        setDays('all');
                        setHideBound(false);
                        searchInputRef.current?.focus();
                      }}
                    >
                      重置搜索与筛选
                    </button>
                  )}
                </>
              )}
            </div>
          ) : (
            <ScrollArea
              layout="fill"
              size="comfortable"
              topShadow
              viewportRef={viewportRef}
              viewportClassName="conv-picker-viewport"
              onScroll={(e) => setScrollTop(e.currentTarget.scrollTop)}
            >
              <div className="conv-picker-spacer" style={{ height: filtered.length * ROW_HEIGHT }}>
                <div
                  role="listbox"
                  aria-label={isGroup ? '群聊列表' : '单聊列表'}
                  aria-multiselectable={batchMode}
                  className="conv-picker-window"
                  style={{ transform: `translate3d(0, ${startIdx * ROW_HEIGHT}px, 0)` }}
                >
                  {visibleSlice.map((c, offset) => {
                    const idx = startIdx + offset;
                    const key = conversationOptionKey(c);
                    const isSelected = validSelectedKeys.has(key);
                    const isActive = idx === safeActiveIndex;
                    const bound = boundByConvKey.get(key);
                    const boundNames = bound
                      ? bound.projectIds
                          .map((pid) => projectMap.get(pid)?.name ?? '')
                          .filter(Boolean)
                          .join('、')
                      : '';
                    const cleanNick = c.type === 'single' ? (c.nickName ?? '').trim() : '';
                    const showNick = Boolean(cleanNick && cleanNick !== c.title.trim());
                    const recentHighlight = c.lastModify > 0 && openedAt - c.lastModify < 7 * DAY_MS;

                    return (
                      <div
                        key={key}
                        role="option"
                        aria-selected={isSelected}
                        className={`conv-picker-row${isSelected ? ' is-selected' : isActive ? ' is-active' : ''}`}
                        onClick={() => handleRowClick(c, idx)}
                        onDoubleClick={() => handleRowDoubleClick(c)}
                      >
                        {batchMode ? (
                          <span className={`conv-picker-checkbox${isSelected ? ' on' : ''}`} aria-hidden="true">
                            {isSelected && <Check size={10} strokeWidth={3} />}
                          </span>
                        ) : (
                          <span
                            className={`binding-kind-icon conv-picker-row-icon ${
                              c.type === 'group' ? 'is-group' : 'is-direct'
                            }`}
                            aria-hidden="true"
                          >
                            {c.type === 'group' ? <Users size={12} /> : <User size={12} />}
                          </span>
                        )}

                        <div className="conv-picker-row-main">
                          <span className="conv-picker-row-title" title={c.title}>
                            {renderHighlighted(c.title, tokens)}
                          </span>
                          {c.type === 'group' && c.memberCount > 0 && (
                            <span className="conv-picker-row-meta">{c.memberCount}人</span>
                          )}
                          {showNick && (
                            <span className="conv-picker-row-meta conv-picker-row-nick" title={`昵称：${cleanNick}`}>
                              {renderHighlighted(cleanNick, tokens)}
                            </span>
                          )}
                          {bound && (
                            <span
                              className="conv-picker-bound-pill"
                              title={boundNames ? `已关联：${boundNames}` : '已关联'}
                            >
                              已关联
                            </span>
                          )}
                        </div>

                        <div className="conv-picker-row-right">
                          {c.lastModify > 0 && (
                            <span className={`conv-picker-row-time${recentHighlight ? ' is-recent' : ''}`}>
                              {formatCompactActivityTime(c.lastModify, openedAt)}
                            </span>
                          )}
                          {!batchMode && isSelected && <Check size={14} className="conv-picker-row-check" />}
                        </div>
                      </div>
                    );
                  })}
                </div>
              </div>
            </ScrollArea>
          )}
        </div>

        {/* 底部栏 */}
        <div className="modal-foot conv-picker-foot">
          {onManualFallback ? (
            <button type="button" className="link-btn" onClick={() => onManualFallback(kind)}>
              找不到会话？手动填写会话 ID
            </button>
          ) : (
            <span />
          )}

          <div className="conv-picker-foot-actions">
            <span className="conv-picker-foot-summary">
              {selectedCount === 0
                ? batchMode
                  ? '勾选 1 个或多个会话'
                  : '点击或回车选择'
                : batchMode
                  ? `已勾选 ${selectedCount} 个`
                  : '已选 1 个会话'}
            </span>
            <button type="button" className="btn" onClick={onClose}>
              取消
            </button>
            <button type="button" className="btn primary" disabled={selectedCount === 0} onClick={handleConfirmClick}>
              {batchMode && selectedCount > 0 ? `下一步：批量绑定 (${selectedCount})` : confirmLabel}
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
