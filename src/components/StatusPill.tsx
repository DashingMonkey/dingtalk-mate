import { STATUS_META } from '../lib';
import type { TodoStatus } from '../../shared/api';

export function StatusPill({ status }: { status: TodoStatus }) {
  const meta = STATUS_META[status] ?? { label: status, tone: 'neutral' };
  return (
    <span className={`status-pill tone-${meta.tone}${status === 'detecting' ? ' is-analyzing' : ''}`}>
      {status === 'detecting' && <span className="pill-spinner" aria-hidden="true" />}
      {meta.label}
    </span>
  );
}
