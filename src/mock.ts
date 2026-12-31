import type {
  AuditConversationSummary,
  AuditExportInput,
  AuditExportResult,
  AuditStats,
  AuditTodoExportInput,
  Binding,
  BindingSaveInput,
  Bootstrap,
  ModelInfo,
  ModelProbe,
  ModelSaveInput,
  Project,
  ProjectSaveInput,
  RemoteModelInfo,
  Settings,
  TaskExportSaveResult,
  Todo,
  TodoImageData,
} from '../shared/api';
import type { RpcMethod } from '../shared/methods';
import { isLoopbackBaseUrl, sameApiOrigin } from './lib';

const now = Date.now();

const state: Bootstrap = {
  settings: {
    theme: 'light',
    accent: 'blue',
    dingtalkDir: '/Users/dev/Library/Application Support/DingTalk/123456_v3',
    uid: '10001',
    pollIntervalSecs: 5,
    fallbackAllProjects: true,
    autoMergeFollowups: true,
    filterChitchat: true,
    minimizeToTray: true,
    auditEnabled: false,
  },
  projects: [
    {
      id: 'proj_oms',
      name: 'OMS 订单履约中台',
      aliases: ['oms', '订单中心', 'oms-core', '履约'],
      path: '/Users/dev/repos/oms-core',
      notes: 'Spring Boot + MyBatis，负责下单、优惠券核销、售后单与库存预占',
      createdAt: now - 86_400_000 * 5,
      updatedAt: now - 86_400_000 * 2,
    },
    {
      id: 'proj_wms',
      name: 'WMS 仓储出库系统',
      aliases: ['wms', '仓储', '出库单', '拣货'],
      path: '/Users/dev/repos/wms-service',
      notes: '管理出库波次、库存台账与三方物流回传',
      createdAt: now - 86_400_000 * 4,
      updatedAt: now - 86_400_000,
    },
    {
      id: 'proj_bi',
      name: 'BI 经营分析与对账报表',
      aliases: ['bi', '报表', '对账', '月结SQL'],
      path: '/Users/dev/repos/bi-reports',
      notes: '包含 MyBatis XML 与 ClickHouse/MySQL 汇总口径 SQL',
      createdAt: now - 86_400_000 * 3,
      updatedAt: now - 3_600_000 * 6,
    },
  ],
  bindings: [
    {
      id: 'bind_1',
      source: 'dingtalk:main',
      kind: 'group',
      targetId: 'cid_impl_north',
      targetName: '华东实施交付支持群',
      projectIds: ['proj_oms', 'proj_wms'],
      autoProjectIds: [],
      hint: '优先排查 release/2.8 分支，涉及大客户华东仓配置',
      enabled: true,
      createdAt: now - 86_400_000 * 2,
      updatedAt: now - 3_600_000 * 5,
    },
    {
      id: 'bind_2',
      source: 'dingtalk:main',
      kind: 'direct',
      targetId: '20002',
      targetName: '周明（数据开发）',
      projectIds: ['proj_bi', 'proj_oms'],
      autoProjectIds: [],
      hint: '常用对账报表与订单明细 SQL 口径',
      enabled: true,
      createdAt: now - 86_400_000,
      updatedAt: now - 3_600_000 * 2,
    },
  ],
  conversations: [
    {
      source: 'dingtalk:main',
      cid: 'cid_impl_north',
      type: 'group',
      title: '华东实施交付支持群',
      otherUid: '',
      memberCount: 26,
      lastModify: now - 180_000,
    },
    {
      source: 'dingtalk:main',
      cid: '10001:20002',
      type: 'single',
      title: '周明（数据开发）',
      nickName: '明哥',
      otherUid: '20002',
      memberCount: 2,
      lastModify: now - 900_000,
    },
    {
      source: 'dingtalk:main',
      cid: 'cid_prod_pm',
      type: 'group',
      title: '订单产品需求评审群',
      otherUid: '',
      memberCount: 15,
      lastModify: now - 2_400_000,
    },
    {
      source: 'dingtalk:main',
      cid: 'cid_east_wms',
      type: 'group',
      title: '【华东】星辰零售 WMS 现场答疑群',
      otherUid: '',
      memberCount: 38,
      lastModify: now - 3_600_000 * 5,
    },
    {
      source: 'dingtalk:main',
      cid: 'cid_archive_2024',
      type: 'group',
      title: '2024 华东仓迁移归档群',
      otherUid: '',
      memberCount: 19,
      lastModify: now - 86_400_000 * 120,
    },
    {
      source: 'dingtalk:main',
      cid: '10001:30001',
      type: 'single',
      title: '陈静（实施）',
      nickName: 'Grace Chen',
      otherUid: '30001',
      memberCount: 2,
      lastModify: now - 3_600_000 * 2,
    },
    {
      source: 'dingtalk:main',
      cid: '10001:30002',
      type: 'single',
      title: '林思琪（WMS产品）',
      nickName: 'Siqi',
      otherUid: '30002',
      memberCount: 2,
      lastModify: now - 86_400_000 * 4,
    },
  ],
  todos: [
    {
      id: 'todo_1',
      msgKey: 'mock_1',
      msgId: 101,
      cid: 'cid_impl_north',
      convType: 'group',
      convTitle: '华东实施交付支持群',
      senderId: 30001,
      senderName: '陈静（实施）',
      title: '核实售后单部分退款时优惠券金额是否重复扣减',
      intent: 'bug',
      projectPath: '/Users/dev/repos/oms-core',
      projectIds: ['proj_oms'],
      routingMode: 'bound',
      routingReason: '命中群聊「华东实施交付支持群」关联项目 OMS，并自动归并了同会话 1 条追问。',
      content: '@我 客户反馈售后单做部分退款的时候，优惠券分摊金额被多扣了一次，麻烦看下代码是不是 bug？',
      msgTime: now - 420_000,
      trigger: 'mention',
      status: 'reviewing',
      error: null,
      reportMd: `## 定位结论\n- **确认是 Bug**（部分退款分支未扣除已退优惠券分摊额）。\n- \`src/main/java/com/oms/refund/RefundCalcService.java:142\` 在计算 \`refundableAmount\` 时直接减去了整单 \`order.getCouponDiscount()\`，未按本次退款 SKU 占比分摊。\n- 补充检查：同文件 \`168\` 行的整单退款分支逻辑正常，因此仅部分退款会复现。\n\n## 建议回复\n确认是部分退款场景的 Bug：RefundCalcService.java:142 直接扣了整单优惠券金额，没有按本次退款商品金额做比例分摊。整单退不受影响，我这边排期修一下按子单分摊后提测。`,
      replyDraft:
        '确认是部分退款场景的 Bug：RefundCalcService.java:142 直接扣了整单优惠券金额，没有按本次退款商品金额做比例分摊。整单退不受影响，我这边排期修一下按子单分摊后提测。',
      sqlSnippet: null,
      toolTrace: [
        {
          tool: 'search_code',
          project: 'OMS 订单履约中台',
          args: 'query="couponDiscount" path="src/main/java/com/oms/refund"',
          resultSummary: '命中 3 处引用',
        },
        {
          tool: 'read_file',
          project: 'OMS 订单履约中台',
          args: 'path="src/main/java/com/oms/refund/RefundCalcService.java" lines=125..185',
          resultSummary: '读取 61 行，定位到部分退款扣减逻辑',
        },
      ],
      messages: [
        {
          id: 'm1',
          taskId: 'todo_1',
          msgKey: 'mock_1',
          senderId: 30001,
          senderName: '陈静（实施）',
          isMine: false,
          content: '@我 客户反馈售后单做部分退款的时候，优惠券分摊金额被多扣了一次，麻烦看下代码是不是 bug？',
          msgTime: now - 420_000,
          autoMerged: false,
        },
        {
          id: 'm2',
          taskId: 'todo_1',
          msgKey: 'mock_1b',
          senderId: 30001,
          senderName: '陈静（实施）',
          isMine: false,
          content: '补充一下，整单全退的时候金额是对的，只有拆单部分退才不对。',
          images: ['mock://refund-calc-screenshot.svg'],
          msgTime: now - 300_000,
          autoMerged: true,
        },
      ],
      durationMs: 2450,
      usage: {
        inputTokens: 15210,
        outputTokens: 3210,
        totalTokens: 18420,
        cachedInputTokens: 11400,
        reasoningTokens: 1450,
      },
      usageModel: 'deepseek-flash',
      createdAt: now - 420_000,
      updatedAt: now - 290_000,
      copiedAt: null,
      completedAt: null,
      customPrompt: '优先排查 release/2.8 分支，涉及大客户华东仓配置',
      contextSummary: '',
    },
    {
      id: 'todo_2',
      msgKey: 'mock_2',
      msgId: 102,
      cid: '10001:20002',
      convType: 'single',
      convTitle: '周明（数据开发）',
      senderId: 20002,
      senderName: '周明（数据开发）',
      title: '提取 BI 月结对账报表应收实收汇总 SQL',
      intent: 'sql',
      projectPath: '/Users/dev/repos/bi-reports',
      projectIds: ['proj_bi'],
      routingMode: 'bound',
      routingReason: '命中联系人「周明（数据开发）」关联项目 BI 经营分析与对账报表。',
      content: '能不能把月结对账报表里按门店汇总应收和实收的那个 SQL 发我一下？我要核对下口径。',
      msgTime: now - 1_200_000,
      trigger: 'direct',
      status: 'reviewing',
      error: null,
      reportMd: `## 定位结论\n- 在 \`mapper/MonthlyReconcileMapper.xml:54-82\` 找到月结对账按门店汇总 SQL。\n- 关键口径：排除了 \`status = 'CANCELLED'\` 与 \`is_test_store = 1\` 的测试门店，实收金额为 \`paid_amount - refunded_amount\`。\n\n## SQL 语句\n\`\`\`sql\nSELECT\n  o.store_id,\n  s.store_name,\n  SUM(o.receivable_amount) AS total_receivable,\n  SUM(o.paid_amount - IFNULL(o.refunded_amount, 0)) AS total_received\nFROM oms_order_settlement o\nJOIN dim_store s ON s.id = o.store_id\nWHERE o.bill_month = #{billMonth}\n  AND o.status <> 'CANCELLED'\n  AND s.is_test_store = 0\nGROUP BY o.store_id, s.store_name\nORDER BY total_received DESC;\n\`\`\`\n\n## 建议回复\n在 MonthlyReconcileMapper.xml:54 找到月结对账汇总 SQL 了，口径排除了已取消单和测试门店（is_test_store = 0），实收是 paid_amount 减 refunded_amount，SQL 我直接贴下面。`,
      replyDraft:
        '在 MonthlyReconcileMapper.xml:54 找到月结对账汇总 SQL 了，口径排除了已取消单和测试门店（is_test_store = 0），实收是 paid_amount 减 refunded_amount，SQL 我直接贴下面。',
      sqlSnippet: `SELECT
  o.store_id,
  s.store_name,
  SUM(o.receivable_amount) AS total_receivable,
  SUM(o.paid_amount - IFNULL(o.refunded_amount, 0)) AS total_received
FROM oms_order_settlement o
JOIN dim_store s ON s.id = o.store_id
WHERE o.bill_month = #{billMonth}
  AND o.status <> 'CANCELLED'
  AND s.is_test_store = 0
GROUP BY o.store_id, s.store_name
ORDER BY total_received DESC;`,
      toolTrace: [
        {
          tool: 'search_sql',
          project: 'BI 经营分析与对账报表',
          args: 'query="receivable_amount"',
          resultSummary: '命中 mapper/MonthlyReconcileMapper.xml',
        },
        {
          tool: 'read_file',
          project: 'BI 经营分析与对账报表',
          args: 'path="mapper/MonthlyReconcileMapper.xml" lines=45..95',
          resultSummary: '提取完整 SELECT 汇总语句',
        },
      ],
      messages: [
        {
          id: 'm3',
          taskId: 'todo_2',
          msgKey: 'mock_2',
          senderId: 20002,
          senderName: '周明（数据开发）',
          isMine: false,
          content: '能不能把月结对账报表里按门店汇总应收和实收的那个 SQL 发我一下？我要核对下口径。',
          msgTime: now - 1_200_000,
          autoMerged: false,
        },
      ],
      durationMs: 1820,
      usage: {
        inputTokens: 9840,
        outputTokens: 1680,
        totalTokens: 11520,
        cachedInputTokens: 6120,
      },
      usageModel: 'deepseek-flash',
      createdAt: now - 1_200_000,
      updatedAt: now - 1_180_000,
      copiedAt: null,
      completedAt: null,
      customPrompt: '常用对账报表与订单明细 SQL 口径',
      contextSummary: '',
    },
    {
      id: 'todo_3',
      msgKey: 'mock_3',
      msgId: 103,
      cid: 'cid_prod_pm',
      convType: 'group',
      convTitle: '订单产品需求评审群',
      senderId: 40001,
      senderName: '林峰（产品）',
      title: '评估出库单页面新增「强制波次合单」按钮的可行性',
      intent: 'feasibility',
      projectPath: '/Users/dev/repos/wms-service',
      projectIds: ['proj_wms'],
      routingMode: 'fallback',
      routingReason: '该群未显式绑定项目，已通过全量项目库别名「出库单 / 波次」兜底路由至 WMS 仓储出库系统。',
      content: '@我 能不能在出库单列表页加一个“强制波次合单”按钮，允许跨货主合并拣货？先帮我看看改动大不大。',
      msgTime: now - 2_600_000,
      trigger: 'mention',
      status: 'reviewing',
      error: null,
      reportMd: `## 定位结论\n- **可行，但属于中等改造（约 3~4 人日）**，不建议直接放开跨货主合单。\n- \`src/wave/WaveMergeValidator.java:48\` 强校验了 \`ownerId\` 一致性；下游 \`PickingTaskService.java:210\` 依赖单一 \`ownerId\` 回写账套与库存扣减。\n- 如需支持，需要给波次明细表增加 \`owner_id\` 维度并拆分回传逻辑。\n\n## 建议回复\n看了下 WMS 代码，目前波次表和拣货回传都是按单货主设计的（WaveMergeValidator.java:48 强校验 ownerId 一致），放开跨货主合单要改波次明细表结构和下游库存回写，大概 3~4 人日；如果只做同货主强制合单，半天就能上。`,
      replyDraft:
        '看了下 WMS 代码，目前波次表和拣货回传都是按单货主设计的（WaveMergeValidator.java:48 强校验 ownerId 一致），放开跨货主合单要改波次明细表结构和下游库存回写，大概 3~4 人日；如果只做同货主强制合单，半天就能上。',
      sqlSnippet: null,
      toolTrace: [
        {
          tool: 'search_text',
          project: 'WMS 仓储出库系统',
          args: 'query="WaveMerge"',
          resultSummary: '定位到 WaveMergeValidator.java 与 PickingTaskService.java',
        },
      ],
      messages: [
        {
          id: 'm4',
          taskId: 'todo_3',
          msgKey: 'mock_3',
          senderId: 40001,
          senderName: '林峰（产品）',
          isMine: false,
          content: '@我 能不能在出库单列表页加一个“强制波次合单”按钮，允许跨货主合并拣货？先帮我看看改动大不大。',
          msgTime: now - 2_600_000,
          autoMerged: false,
        },
      ],
      durationMs: 2940,
      usage: {
        inputTokens: 21300,
        outputTokens: 2890,
        totalTokens: 24190,
        cachedInputTokens: 14200,
      },
      usageModel: 'deepseek-flash',
      createdAt: now - 2_600_000,
      updatedAt: now - 2_580_000,
      copiedAt: null,
      completedAt: null,
      customPrompt: '',
      contextSummary: '',
    },
  ],
  source: {
    sourceId: 'dingtalk:main',
    platform: 'dingtalk',
    configured: true,
    dir: '/Users/dev/Library/Application Support/DingTalk/123456_v3',
    version: 'v3',
    uid: '10001',
    ok: true,
    error: null,
    paused: false,
    pauseReason: null,
    lastSyncAt: now - 4000,
    lastSyncError: null,
    conversationCount: 3,
    messageCount: 1284,
    latestMessageAt: now - 180_000,
    cursorMs: now - 180_000,
    fingerprint: 'demo-wal-ok',
  },
  sources: [],
  model: {
    presetId: 'deepseek',
    baseUrl: 'https://api.deepseek.com',
    model: 'deepseek-flash',
    thinking: 'default',
    maxRounds: 24,
    timeoutSecs: 120,
    hasKey: true,
    requiresKey: true,
  },
  cursorMs: now - 180_000,
  appVersion: '0.3.0-preview',
};

let mockBindingSeq = 0;

function clone<T>(v: T): T {
  return JSON.parse(JSON.stringify(v));
}

function requireItem<T>(item: T | undefined, label = '记录'): T {
  if (item === undefined) {
    throw new Error(`${label}不存在`);
  }
  return item;
}

function bindingTargetForTodo(todo: Todo) {
  if (todo.convType === 'single') {
    const sender = String(todo.senderId ?? '').trim();
    const hasSender = sender.length > 0 && sender !== '0';
    const matchIds = [todo.cid];
    if (hasSender) {
      matchIds.push(sender);
    } else if (todo.cid.includes(':')) {
      const [a, b] = todo.cid.split(':');
      const me = state.settings.uid.trim();
      const other = me && b === me ? a : b;
      if (other && !matchIds.includes(other)) matchIds.push(other);
    }
    return {
      kind: 'direct' as const,
      primaryId: hasSender ? sender : (matchIds[1] ?? todo.cid),
      name: todo.senderName || todo.convTitle,
      matchIds,
    };
  }
  return {
    kind: 'group' as const,
    primaryId: todo.cid,
    name: todo.convTitle,
    matchIds: [todo.cid],
  };
}

function findBindingForTodo(todo: Todo): Binding | undefined {
  const target = bindingTargetForTodo(todo);
  return state.bindings.find(
    (b) => b.kind === target.kind && (b.targetId === target.primaryId || target.matchIds.includes(b.targetId)),
  );
}

export async function mockRpc<T>(method: RpcMethod, params: unknown = {}): Promise<T> {
  const p = (params ?? {}) as Record<string, unknown>;
  switch (method) {
    case 'app.bootstrap':
      return clone({ ...state, sources: [state.source] }) as T;
    case 'app.copy':
      if (typeof navigator !== 'undefined' && navigator.clipboard) {
        await navigator.clipboard.writeText(String(p.text ?? '')).catch(() => {});
      }
      return { ok: true } as T;
    case 'app.pickDirectory':
      return { path: '/Users/dev/repos/new-project' } as T;
    case 'app.openPath':
    case 'app.openExternal':
    case 'app.quit':
    case 'window.minimize':
    case 'window.toggleMaximize':
    case 'window.close':
    case 'window.show':
    case 'window.setAppearance':
      return { ok: true } as T;
    case 'window.state':
      return { platform: 'darwin', maximized: false, fullScreen: false } as T;
    case 'app.checkUpdates':
      return { state: 'current' } as T;
    case 'settings.save': {
      state.settings = { ...state.settings, ...(p as unknown as Settings) };
      return clone(state.settings) as T;
    }
    case 'project.save': {
      const input = p as unknown as ProjectSaveInput;
      const ts = Date.now();
      if (input.id) {
        const idx = state.projects.findIndex((x) => x.id === input.id);
        if (idx >= 0) {
          state.projects[idx] = { ...state.projects[idx], ...input, id: input.id, updatedAt: ts };
          return clone(state.projects[idx]) as T;
        }
      }
      const created: Project = {
        id: `proj_${ts}`,
        name: input.name,
        aliases: input.aliases ?? [],
        path: input.path,
        notes: input.notes ?? '',
        createdAt: ts,
        updatedAt: ts,
      };
      state.projects.unshift(created);
      return clone(created) as T;
    }
    case 'project.delete': {
      const id = String(p.id ?? '');
      const deleted = state.projects.find((x) => x.id === id);
      state.projects = state.projects.filter((x) => x.id !== id);
      state.bindings = state.bindings.map((b) => ({
        ...b,
        projectIds: b.projectIds.filter((pid) => pid !== id),
        autoProjectIds: (b.autoProjectIds ?? []).filter((pid) => pid !== id),
      }));
      // 对齐后端 H4：删除项目后撤销非终态任务对已删除目录的引用
      state.todos = state.todos.map((t) => {
        if (['done', 'voided', 'ignored'].includes(t.status)) return t;
        const nextIds = t.projectIds.filter((pid) => pid !== id);
        const pathRemoved = deleted && t.projectPath === deleted.path;
        if (nextIds.length === t.projectIds.length && !pathRemoved) return t;
        const nextPrimary = nextIds
          .map((pid) => state.projects.find((proj) => proj.id === pid)?.path)
          .find((path): path is string => Boolean(path));
        return {
          ...t,
          projectIds: nextIds,
          projectPath: nextPrimary ?? '',
          status: nextIds.length === 0 && ['pending', 'detecting'].includes(t.status) ? 'stopped' : t.status,
          updatedAt: Date.now(),
        };
      });
      return { ok: true } as T;
    }
    case 'binding.save': {
      const input = p as unknown as BindingSaveInput;
      const ts = Date.now();
      if (input.id) {
        const idx = state.bindings.findIndex((x) => x.id === input.id);
        if (idx >= 0) {
          const old = state.bindings[idx];
          const nextSource = input.source?.trim() || old.source || 'dingtalk:main';
          const conflict = state.bindings.find(
            (x) =>
              x.id !== old.id &&
              (x.source || 'dingtalk:main') === nextSource &&
              x.kind === input.kind &&
              x.targetId === input.targetId,
          );
          if (conflict) {
            throw new Error(`会话「${conflict.targetName}」已存在关联规则，请直接编辑原规则或选择其他会话`);
          }
          const autoProjectIds = (input.projectIds ?? []).filter((pid) => (old.autoProjectIds ?? []).includes(pid));
          state.bindings[idx] = {
            ...old,
            ...input,
            id: input.id,
            source: nextSource,
            autoProjectIds,
            updatedAt: ts,
          };
          return clone(state.bindings[idx]) as T;
        }
      }
      const nextSource = input.source?.trim() || 'dingtalk:main';
      const dupIdx = state.bindings.findIndex(
        (x) => (x.source || 'dingtalk:main') === nextSource && x.kind === input.kind && x.targetId === input.targetId,
      );
      if (dupIdx >= 0) {
        const old = state.bindings[dupIdx];
        state.bindings[dupIdx] = {
          ...old,
          targetName: input.targetName,
          projectIds: input.projectIds ?? [],
          hint: input.hint ?? '',
          enabled: input.enabled ?? true,
          updatedAt: ts,
        };
        return clone(state.bindings[dupIdx]) as T;
      }
      const created: Binding = {
        id: `bind_${ts}_${++mockBindingSeq}`,
        source: nextSource,
        kind: input.kind,
        targetId: input.targetId,
        targetName: input.targetName,
        projectIds: input.projectIds ?? [],
        autoProjectIds: [],
        hint: input.hint ?? '',
        enabled: input.enabled ?? true,
        createdAt: ts,
        updatedAt: ts,
      };
      state.bindings.unshift(created);
      return clone(created) as T;
    }
    case 'binding.delete': {
      const id = String(p.id ?? '');
      state.bindings = state.bindings.filter((x) => x.id !== id);
      return { ok: true } as T;
    }
    case 'binding.toggle': {
      const id = String(p.id ?? '');
      const enabled = Boolean(p.enabled);
      const item = requireItem(
        state.bindings.find((x) => x.id === id),
        '关联规则',
      );
      item.enabled = enabled;
      item.updatedAt = Date.now();
      return clone(item) as T;
    }
    case 'todo.complete': {
      const todo = requireItem(
        state.todos.find((t) => t.id === p.id),
        '任务',
      );
      todo.status = 'done';
      if (typeof p.reply === 'string') todo.replyDraft = p.reply;
      todo.completedAt = Date.now();
      todo.updatedAt = Date.now();
      return clone(todo) as T;
    }
    case 'todo.void': {
      const todo = requireItem(
        state.todos.find((t) => t.id === p.id),
        '任务',
      );
      todo.status = 'voided';
      todo.error = null;
      todo.completedAt = null;
      todo.updatedAt = Date.now();
      return clone(todo) as T;
    }
    case 'todo.stop': {
      const todo = requireItem(
        state.todos.find((t) => t.id === p.id),
        '任务',
      );
      if (todo.status === 'pending' || todo.status === 'detecting') {
        todo.status = 'stopped';
        todo.error = null;
        todo.updatedAt = Date.now();
      }
      return clone(todo) as T;
    }
    case 'todo.setProjects': {
      const todo = requireItem(
        state.todos.find((t) => t.id === p.id),
        '任务',
      );
      const ids = Array.from(new Set((Array.isArray(p.projectIds) ? (p.projectIds as string[]) : []).filter(Boolean)));
      const matched = ids
        .map((pid) => state.projects.find((proj) => proj.id === pid))
        .filter((proj): proj is NonNullable<typeof proj> => Boolean(proj));
      if (matched.length === 0) {
        throw new Error('请至少选择一个关联项目');
      }
      todo.projectIds = matched.map((proj) => proj.id);
      todo.projectPath = matched[0].path;
      todo.routingMode = 'manual';
      todo.routingReason = `已手动改派关联项目：${matched.map((proj) => proj.name).join('、')}`;
      if (!['done', 'voided', 'ignored'].includes(todo.status)) {
        todo.status = 'stopped';
        todo.error = null;
        todo.reportMd = null;
        todo.replyDraft = null;
        todo.sqlSnippet = null;
        todo.toolTrace = [];
        todo.durationMs = null;
        todo.copiedAt = null;
        todo.completedAt = null;
        todo.updatedAt = Date.now();
      }
      return clone(todo) as T;
    }
    case 'todo.ignore': {
      const todo = requireItem(
        state.todos.find((t) => t.id === p.id),
        '任务',
      );
      todo.status = 'ignored';
      todo.error = null;
      todo.completedAt = null;
      todo.updatedAt = Date.now();
      return clone(todo) as T;
    }
    case 'todo.restore': {
      const todo = requireItem(
        state.todos.find((t) => t.id === p.id),
        '任务',
      );
      if (['done', 'voided', 'ignored'].includes(todo.status)) {
        const hasReport = Boolean(todo.reportMd?.trim());
        const hasProject = todo.projectIds.length > 0 || Boolean(todo.projectPath.trim());
        todo.status = hasReport ? 'reviewing' : hasProject ? 'pending' : 'stopped';
        if (todo.intent === 'chitchat') todo.intent = 'general';
        todo.error = null;
        todo.completedAt = null;
        todo.updatedAt = Date.now();
      }
      return clone(todo) as T;
    }
    case 'todo.recheck':
    case 'todo.reopen': {
      const todo = requireItem(
        state.todos.find((t) => t.id === p.id),
        '任务',
      );
      const hasProject = todo.projectIds.length > 0 || Boolean(todo.projectPath.trim());
      todo.status = hasProject ? 'pending' : 'stopped';
      if (todo.intent === 'chitchat') todo.intent = 'general';
      todo.error = null;
      todo.reportMd = null;
      todo.replyDraft = null;
      todo.sqlSnippet = null;
      todo.toolTrace = [];
      todo.durationMs = null;
      todo.copiedAt = null;
      todo.completedAt = null;
      todo.updatedAt = Date.now();
      return clone(todo) as T;
    }
    case 'todo.delete': {
      state.todos = state.todos.filter((t) => t.id !== p.id);
      return { ok: true } as T;
    }
    case 'todo.saveDraft': {
      const todo = requireItem(
        state.todos.find((t) => t.id === p.id),
        '任务',
      );
      todo.replyDraft = String(p.reply ?? '');
      if (!['done', 'voided', 'ignored'].includes(todo.status)) {
        todo.updatedAt = Date.now();
      }
      return clone(todo) as T;
    }
    case 'todo.saveMarkdown': {
      const markdown = String(p.markdown ?? '');
      if (!markdown.trim()) {
        throw new Error('导出内容不能为空');
      }
      const res: TaskExportSaveResult = {
        savedPath: String(p.suggestedFilename ?? 'dingtalkmate-tasks.md'),
        savedDir: null,
        cancelled: false,
      };
      return res as T;
    }
    case 'todo.markCopied': {
      const todo = requireItem(
        state.todos.find((t) => t.id === p.id),
        '任务',
      );
      todo.copiedAt = Date.now();
      return clone(todo) as T;
    }
    case 'todo.readImage': {
      const svg = `<svg xmlns="http://www.w3.org/2000/svg" width="920" height="540" viewBox="0 0 920 540"><rect width="920" height="540" rx="16" fill="#182028"/><rect x="28" y="28" width="864" height="484" rx="12" fill="#0f151b" stroke="#2c3a47"/><text x="56" y="78" fill="#8fb3c9" font-family="ui-monospace,monospace" font-size="18">OMS 售后部分退款明细（预览示例截图）</text><rect x="56" y="106" width="808" height="1" fill="#25323e"/><text x="56" y="152" fill="#e6edf3" font-family="ui-monospace,monospace" font-size="16">订单号: SO202612250089   实付: ¥280.00   优惠券: ¥40.00</text><text x="56" y="194" fill="#e6edf3" font-family="ui-monospace,monospace" font-size="16">本次部分退款 SKU-A (原价 ¥160.00) 应分摊优惠券: ¥20.00</text><rect x="56" y="226" width="808" height="64" rx="8" fill="#3a1d22" stroke="#7a323b"/><text x="76" y="264" fill="#ff9da7" font-family="ui-monospace,monospace" font-size="17">实际可退金额异常: ¥120.00（重复扣减了整单优惠券 ¥40.00）</text><text x="56" y="340" fill="#7d90a1" font-family="ui-monospace,monospace" font-size="14">RefundCalcService.java:142 -> refundable = skuAmount - order.getCouponDiscount()</text></svg>`;
      const dataUrl = `data:image/svg+xml;charset=utf-8,${encodeURIComponent(svg)}`;
      const bytes = new TextEncoder().encode(svg).length;
      const res: TodoImageData = { dataUrl, mime: 'image/svg+xml', bytes };
      return res as T;
    }
    case 'todo.bindingCandidates': {
      const todo = state.todos.find((t) => t.id === p.id);
      if (!todo) return [] as T;
      const traceProjects = new Set(
        todo.toolTrace
          .filter(
            (t) =>
              t.tool !== 'expand_projects' &&
              !t.resultSummary.startsWith('工具执行失败') &&
              !t.resultSummary.startsWith('工具参数不是合法 JSON'),
          )
          .map((t) => t.project),
      );
      const evidenceIds = todo.projectIds.filter((pid) =>
        state.projects.some((proj) => proj.id === pid && traceProjects.has(proj.name)),
      );
      if (evidenceIds.length === 0) return [] as T;
      const binding = findBindingForTodo(todo);
      if (binding && !binding.enabled) return [] as T;
      const bound = new Set(binding?.projectIds ?? []);
      const list = evidenceIds
        .filter((pid) => !bound.has(pid))
        .map((pid) => state.projects.find((proj) => proj.id === pid))
        .filter((proj): proj is Project => Boolean(proj));
      return clone(list) as T;
    }
    case 'todo.rememberProjects': {
      const todo = state.todos.find((t) => t.id === p.id);
      if (!todo) return null as T;
      const ids = Array.isArray(p.projectIds) ? (p.projectIds as string[]) : [];
      const target = bindingTargetForTodo(todo);
      let binding = findBindingForTodo(todo);
      if (binding && !binding.enabled) return null as T;
      if (!binding) {
        binding = {
          id: `bind_${Date.now()}`,
          kind: target.kind,
          targetId: target.primaryId,
          targetName: target.name,
          projectIds: [],
          autoProjectIds: [],
          hint: '',
          enabled: true,
          createdAt: Date.now(),
          updatedAt: Date.now(),
        };
        state.bindings.unshift(binding);
      }
      for (const pid of ids) {
        if (state.projects.some((proj) => proj.id === pid) && !binding.projectIds.includes(pid)) {
          binding.projectIds.push(pid);
          binding.autoProjectIds.push(pid);
        }
      }
      binding.updatedAt = Date.now();
      return clone(binding) as T;
    }
    case 'model.save': {
      const input = p as unknown as ModelSaveInput;
      const sameOrigin = sameApiOrigin(state.model.baseUrl, input.baseUrl);
      const hasKey = input.clearKey
        ? false
        : Boolean(input.apiKey?.trim())
          ? true
          : sameOrigin
            ? state.model.hasKey
            : false;
      const next: ModelInfo = {
        presetId: input.presetId,
        baseUrl: input.baseUrl,
        model: input.model,
        thinking: input.thinking,
        maxRounds: 24,
        timeoutSecs: Math.min(600, Math.max(15, Math.round(input.timeoutSecs || 120))),
        hasKey,
        requiresKey: !isLoopbackBaseUrl(input.baseUrl),
      };
      state.model = next;
      return clone(next) as T;
    }
    case 'model.probe': {
      const targetUrl = String(p.baseUrl ?? state.model.baseUrl);
      const needsKey = !isLoopbackBaseUrl(targetUrl);
      const ignoreStored = Boolean(p.ignoreStoredKey);
      const sameOrigin = sameApiOrigin(state.model.baseUrl, targetUrl);
      const effectiveKey =
        Boolean(String(p.apiKey ?? '').trim()) || (!ignoreStored && sameOrigin && state.model.hasKey);
      if (needsKey && !effectiveKey) {
        const probe: ModelProbe = { ok: false, message: '请先填写 API Key', latencyMs: null };
        return probe as T;
      }
      const probe: ModelProbe = { ok: true, message: '连接正常（预览模式）', latencyMs: 142 };
      return probe as T;
    }
    case 'model.fetchModels': {
      const list: RemoteModelInfo[] = [
        { id: 'deepseek-flash', contextTokens: 1_000_000 },
        { id: 'deepseek-v4-pro', contextTokens: 1_000_000 },
      ];
      return list as T;
    }
    case 'source.refresh': {
      state.source.lastSyncAt = Date.now();
      return clone(state.source) as T;
    }
    case 'source.resetCursor': {
      state.source.cursorMs = Date.now();
      return clone(state.source) as T;
    }
    case 'audit.stats': {
      const stats: AuditStats = {
        triageLogCount: state.todos.length + 2,
        detectionRunCount: state.todos.filter((t) => Boolean(t.reportMd)).length,
      };
      return stats as T;
    }
    case 'audit.clear': {
      return { ok: true } as T;
    }
    case 'audit.listConversations': {
      if (!state.settings.auditEnabled) {
        throw new Error('请先在设置的高级选项中开启「诊断审计」');
      }
      const list: AuditConversationSummary[] = state.conversations.map((c) => {
        const todoCount = state.todos.filter((t) => t.cid === c.cid).length;
        const bound = state.bindings.find(
          (b) => b.enabled && (b.targetId === c.cid || (c.otherUid && b.targetId === c.otherUid)),
        );
        const boundProjectNames = (bound?.projectIds ?? [])
          .map((pid) => state.projects.find((proj) => proj.id === pid)?.name)
          .filter((n): n is string => Boolean(n));
        return {
          source: c.source || 'dingtalk:main',
          cid: c.cid,
          type: c.type,
          title: c.title,
          otherUid: c.otherUid,
          messageCount: 12 + todoCount * 5,
          myMessageCount: 3 + todoCount,
          todoCount,
          triageCount: todoCount + 1,
          lastMessageAt: c.lastModify,
          boundProjectNames,
        };
      });
      return list as T;
    }
    case 'audit.exportMarkdown': {
      if (!state.settings.auditEnabled) {
        throw new Error('请先在设置的高级选项中开启「诊断审计」');
      }
      const input = p as unknown as AuditExportInput;
      const targetKeys =
        input.targets && input.targets.length > 0 ? new Set(input.targets.map((t) => `${t.source}::${t.cid}`)) : null;
      const selected = state.conversations.filter((c) =>
        targetKeys ? targetKeys.has(`${c.source || 'dingtalk:main'}::${c.cid}`) : (input.cids ?? []).includes(c.cid),
      );
      const md = `# DingTalkMate 聊天与 AI 审计复盘导出（浏览器预览）\n\n- 选中会话：${selected.length} 个\n- 脱敏：${input.redact ? '已开启' : '未开启'}\n- 精简复盘模式：${input.compact ? '已开启' : '未开启'}\n`;
      if (input.mode === 'copy') {
        void navigator.clipboard?.writeText(md).catch(() => {});
      }
      const selectedCids = new Set(selected.map((c) => c.cid));
      const res: AuditExportResult = {
        markdown: md,
        suggestedFilename: `dingtalkmate-audit-${input.days || 30}d-preview.md`,
        conversationCount: selected.length,
        messageCount: selected.length * 10,
        todoCount: state.todos.filter((t) => selectedCids.has(t.cid)).length,
        triageCount: selected.length * 2,
        detectionRunCount: selected.length,
        savedPath: input.mode === 'copy' ? null : 'preview.md',
        cancelled: false,
      };
      return res as T;
    }
    case 'audit.exportTodo': {
      if (!state.settings.auditEnabled) {
        throw new Error('请先在设置的高级选项中开启「诊断审计」');
      }
      const input = p as unknown as AuditTodoExportInput;
      const todo = state.todos.find((t) => t.id === input.todoId);
      const md = `# DingTalkMate 单任务复盘导出（浏览器预览）\n\n- 任务：${todo?.title ?? input.todoId}\n`;
      if (input.mode === 'copy') {
        void navigator.clipboard?.writeText(md).catch(() => {});
      }
      const res: AuditExportResult = {
        markdown: md,
        suggestedFilename: 'dingtalkmate-task-preview.md',
        conversationCount: 1,
        messageCount: todo?.messages.length ?? 0,
        todoCount: todo ? 1 : 0,
        triageCount: 1,
        detectionRunCount: todo?.reportMd ? 1 : 0,
        savedPath: input.mode === 'copy' ? null : 'preview.md',
        cancelled: false,
      };
      return res as T;
    }
    default:
      throw new Error(`未知的方法：${String(method)}`);
  }
}
