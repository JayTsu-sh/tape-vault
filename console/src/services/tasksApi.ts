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
