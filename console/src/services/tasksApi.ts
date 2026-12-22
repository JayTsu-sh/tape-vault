import { apiRequest } from './http';
import type { ApiResponse } from './http';

export type ManagementTaskStatus = 'queued' | 'running' | 'succeeded' | 'failed' | 'cancelled';

export interface ManagementRequestEnvelope<
  TChange extends Record<string, unknown> = Record<string, unknown>,
> {
  version: 1;
  library: string;
  namespace: string;
  epoch: number;
  operation: string;
  change: TChange;
}

export interface ManagementTask {
  version: number;
  library_serial: string;
  namespace: string;
  operation: string;
  epoch: number;
  request: ManagementRequestEnvelope;
  fingerprint: string;
  status: ManagementTaskStatus;
  created_at_millis: number;
  completed_at_millis: number | null;
  owner_epoch: number;
  result: Record<string, unknown> | null;
  execution?: Record<string, unknown> | null;
  progress?: Record<string, unknown> | null;
  stage?: string | null;
  blocking_reason?: string | null;
  waiting_shared_ie?: boolean;
  logical_library?: string | null;
  logical_library_name?: string | null;
  target?: string | null;
}

export const TASK_KIND_LABELS: Record<string, string> = {
  'library-rescan': '重新盘点',
  'media-move': '移动磁带',
  'media-assign': '初始化并分配',
  'media-unassign': '取消分配',
  'media-import': '导入已有数据',
  'media-online': '磁带上线',
  'media-offline': '磁带下线',
  'media-validate': '校验磁带',
  'media-reclaim': '空间回收',
  tape: '磁带策略变更',
  pool: '磁带池变更',
  'pool-delete': '删除磁带池',
  'pool-create': '创建磁带池',
  drive: '驱动器变更',
  'logical-library': '逻辑带库变更',
  'library-handoff': '整库交还/接管',
};

export const TASK_STATUS_LABELS: Record<ManagementTaskStatus, string> = {
  queued: '排队中',
  running: '执行中',
  succeeded: '成功',
  failed: '失败',
  cancelled: '已取消',
};

export function getTaskKind(task: ManagementTask): string {
  const kind = task.request?.change?.kind;
  return typeof kind === 'string' && kind.length > 0 ? kind : '';
}

export function getTaskKindLabel(kind: string | null | undefined): string {
  if (!kind) {
    return '管理操作';
  }
  return TASK_KIND_LABELS[kind] ?? '管理操作';
}

export function extractTaskTarget(task: ManagementTask): string {
  if (typeof task.target === 'string' && task.target.trim().length > 0) {
    return task.target.trim();
  }
  const change = task.request?.change;
  if (change && typeof change === 'object') {
    for (const key of ['barcode', 'pool_name', 'name', 'serial', 'pool', 'id'] as const) {
      const val = change[key];
      if (typeof val === 'string' && val.trim().length > 0) {
        return val.trim();
      }
    }
  }
  if (getTaskKind(task) === 'library-rescan') {
    return task.library_serial;
  }
  return '—';
}

/**
 * Returns a reliable numeric percentage in [0, 100] ONLY when explicit numeric
 * progress fields exist. Returns null when no reliable progress is available (AC11).
 */
export function extractReliableProgressPercent(task: ManagementTask): number | null {
  const progress = task.progress;
  if (!progress || typeof progress !== 'object') {
    return null;
  }
  for (const key of ['percent', 'percentage'] as const) {
    const raw = progress[key];
    if (typeof raw === 'number' && Number.isFinite(raw) && raw >= 0 && raw <= 100) {
      return Math.round(raw);
    }
  }
  const completed = progress.completed;
  const total = progress.total;
  if (
    typeof completed === 'number' &&
    typeof total === 'number' &&
    Number.isFinite(completed) &&
    Number.isFinite(total) &&
    total > 0 &&
    completed >= 0 &&
    completed <= total
  ) {
    return Math.round((completed / total) * 100);
  }
  return null;
}

export function extractTaskBlockingReason(task: ManagementTask): string | null {
  const candidates = [
    task.blocking_reason,
    task.progress?.blocking_reason,
    task.execution?.blocking_reason,
    task.result?.blocking_reason,
  ];
  for (const candidate of candidates) {
    if (typeof candidate === 'string' && candidate.trim().length > 0) {
      return candidate.trim();
    }
  }
  return null;
}

export function isWaitingForSharedIe(task: ManagementTask): boolean {
  if (
    task.waiting_shared_ie === true ||
    task.progress?.waiting_shared_ie === true ||
    task.execution?.waiting_shared_ie === true
  ) {
    return true;
  }
  const reason = extractTaskBlockingReason(task);
  if (!reason) {
    return false;
  }
  return /运维槽位|共享进出口|共享\s*I\/E|shared[_\s-]?ie|ieslot/i.test(reason);
}

export function extractTaskStageText(task: ManagementTask): string {
  const candidates = [
    task.stage,
    task.progress?.stage,
    task.execution?.stage,
  ];
  for (const candidate of candidates) {
    if (typeof candidate === 'string' && candidate.trim().length > 0) {
      return candidate.trim();
    }
  }
  return TASK_STATUS_LABELS[task.status] ?? '未知';
}

export interface TaskListResponse {
  library_serial: string;
  namespace: string;
  items: ManagementTask[];
  next: string | null;
}

export interface PrepareManagementRequestResponse {
  library_serial: string;
  namespace: string;
  request: ManagementRequestEnvelope;
}

export interface BuildManagementRequestParams<
  TChange extends Record<string, unknown> = Record<string, unknown>,
> {
  library: string;
  namespace: string;
  epoch: number;
  operation?: string;
  change: TChange;
}

export function generateOperationUuid(): string {
  if (typeof globalThis.crypto !== 'undefined' && typeof globalThis.crypto.randomUUID === 'function') {
    return globalThis.crypto.randomUUID().toLowerCase();
  }
  const bytes = new Uint8Array(16);
  if (
    typeof globalThis.crypto !== 'undefined' &&
    typeof globalThis.crypto.getRandomValues === 'function'
  ) {
    globalThis.crypto.getRandomValues(bytes);
  } else {
    for (let i = 0; i < 16; i += 1) {
      bytes[i] = Math.floor(Math.random() * 256);
    }
  }
  bytes[6] = (bytes[6] & 0x0f) | 0x40;
  bytes[8] = (bytes[8] & 0x3f) | 0x80;
  const hex = Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('');
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}

export function isTerminalTaskStatus(status: ManagementTaskStatus): boolean {
  return status === 'succeeded' || status === 'failed' || status === 'cancelled';
}

export function isManagementTask(value: unknown): value is ManagementTask {
  if (!value || typeof value !== 'object') {
    return false;
  }
  const record = value as Record<string, unknown>;
  return (
    typeof record.operation === 'string' &&
    typeof record.library_serial === 'string' &&
    typeof record.namespace === 'string' &&
    typeof record.epoch === 'number' &&
    typeof record.status === 'string' &&
    ['queued', 'running', 'succeeded', 'failed', 'cancelled'].includes(record.status)
  );
}

export function sameTaskIdentity(
  value: unknown,
  target: Pick<ManagementTask, 'library_serial' | 'namespace' | 'epoch' | 'operation'>,
): value is ManagementTask {
  return isManagementTask(value) && value.library_serial === target.library_serial &&
    value.namespace === target.namespace && value.epoch === target.epoch &&
    value.operation === target.operation;
}

export function taskIdentity(task: ManagementTask): string {
  return JSON.stringify([task.library_serial, task.namespace, task.epoch, task.operation]);
}

export function buildManagementRequest<
  TChange extends Record<string, unknown> = Record<string, unknown>,
>(params: BuildManagementRequestParams<TChange>): ManagementRequestEnvelope<TChange> {
  return {
    version: 1,
    library: params.library,
    namespace: params.namespace,
    epoch: params.epoch,
    operation: params.operation ?? generateOperationUuid(),
    change: params.change,
  };
}

export async function listTasks(
  serial: string,
  namespace: string,
  after?: string,
  limit = 100,
  signal?: AbortSignal,
): Promise<TaskListResponse> {
  const query = new URLSearchParams({ limit: String(limit) });
  if (after) {
    query.set('after', after);
  }
  const res = await apiRequest<TaskListResponse>(
    `/libraries/${encodeURIComponent(serial)}/admin/tasks?${query.toString()}`,
    { namespace, signal },
  );
  return res.data;
}

export async function getTask(
  serial: string,
  namespace: string,
  epoch: number,
  operation: string,
  options?: { signal?: AbortSignal; silent?: boolean },
): Promise<ManagementTask> {
  const res = await apiRequest<ManagementTask>(
    `/libraries/${encodeURIComponent(serial)}/admin/tasks/${epoch}/${encodeURIComponent(operation)}`,
    {
      namespace,
      signal: options?.signal,
      silent: options?.silent,
    },
  );
  if (!sameTaskIdentity(res.data, { library_serial: serial, namespace, epoch, operation })) {
    throw Error('任务回执与原查询身份不符');
  }
  return res.data;
}

export async function cancelTask(
  serial: string,
  namespace: string,
  epoch: number,
  operation: string,
): Promise<ManagementTask> {
  const res = await apiRequest<ManagementTask>(
    `/libraries/${encodeURIComponent(serial)}/admin/tasks/${epoch}/${encodeURIComponent(operation)}/cancel`,
    {
      method: 'POST',
      namespace,
    },
  );
  return res.data;
}

export async function prepareManagementRequest(
  serial: string,
  namespace: string,
  request: ManagementRequestEnvelope,
  logicalLibrary?: string,
): Promise<PrepareManagementRequestResponse> {
  const res = await apiRequest<PrepareManagementRequestResponse>(
    `/libraries/${encodeURIComponent(serial)}/admin/requests/prepare`,
    {
      method: 'POST',
      namespace,
      logicalLibrary,
      body: request,
    },
  );
  return res.data;
}

export async function admitManagementRequest(
  serial: string,
  namespace: string,
  request: ManagementRequestEnvelope,
  logicalLibrary?: string,
): Promise<ApiResponse<ManagementTask>> {
  return apiRequest<ManagementTask>(
    `/libraries/${encodeURIComponent(serial)}/admin/requests`,
    {
      method: 'POST',
      namespace,
      logicalLibrary,
      body: request,
    },
  );
}
