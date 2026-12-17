import { previewPrefix } from './mockMode';
import { apiRequest } from './http';
import type { ApiResponse } from './http';
import { buildManagementRequest } from './tasksApi';
import type { ManagementRequestEnvelope, ManagementTask } from './tasksApi';
import type { ReplicatedPoolMember, ReplicatedPoolRecord, TapePurpose } from './types';

export type { ReplicatedPoolMember, ReplicatedPoolRecord };

export interface PoolPolicy {
  media_restriction: string;
  mount_limit: number;
  low_space_warning_enabled: boolean;
  low_space_warning_threshold: number;
  no_space_warning_enabled: boolean;
}

export const DEFAULT_POOL_POLICY: PoolPolicy = {
  media_restriction: 'none',
  mount_limit: 0,
  low_space_warning_enabled: true,
  low_space_warning_threshold: 0,
  no_space_warning_enabled: true,
};

export interface PoolRecord {
  id: string;
  library_serial: string;
  name: string;
  file_limit: number;
  revision: number;
  created_at_millis: number;
  created_at?: string;
  logical_library_id?: string | null;
  logical_library_name?: string | null;
  policy: PoolPolicy;
}

export interface PoolListResponse {
  library_serial: string;
  namespace: string;
  logical_library?: string;
  items: PoolRecord[];
  next: string | null;
}

export interface PoolDetailResponse {
  library_serial: string;
  namespace: string;
  logical_library?: string;
  pool: PoolRecord;
}

export interface PoolCreatePreviewRequest {
  version: 1;
  name: string;
  file_limit: number;
  tapes: string[];
}

export interface PoolCreatePreviewTape {
  barcode: string;
  status: string;
  detail?: string | null;
  reason?: string | null;
  format_required?: boolean;
  [key: string]: unknown;
}

export interface PoolCreatePreviewResponse {
  version: number;
  library_serial: string;
  namespace: string;
  logical_library?: string | null;
  status: 'eligible' | 'blocked' | string;
  name: string;
  name_available: boolean;
  file_limit: number;
  inventory_observed_at?: string | null;
  owner_epoch?: number;
  tapes: PoolCreatePreviewTape[];
  detail?: string | null;
}

export interface CreatePoolPayload {
  version: 1;
  id: string;
  name: string;
  file_limit: number;
  created_at_millis: number;
  policy: PoolPolicy;
  tapes: string[];
  confirm_format: boolean;
}

export interface CreatePoolEmptyResponse {
  library_serial: string;
  namespace: string;
  logical_library?: string;
  created: boolean;
  pool: PoolRecord;
}

export type PoolCreateStatus =
  | 'queued'
  | 'running'
  | 'succeeded'
  | 'blocked'
  | 'failed'
  | 'cancelled';

export interface PoolCreateActiveTape {
  barcode: string;
  epoch?: number;
  operation?: string;
  status?: string;
  progress?: Record<string, unknown> | null;
  checkpoint?: Record<string, unknown> | null;
}

export interface PoolCreateStatusResponse {
  version: number;
  library_serial: string;
  namespace: string;
  logical_library?: string | null;
  id: string;
  name: string;
  file_limit: number;
  status: PoolCreateStatus;
  confirm_format: boolean;
  owner_epoch?: number;
  inventory_observed_at?: string | null;
  tapes: PoolCreatePreviewTape[];
  detail?: string | null;
  pool: PoolRecord | null;
  active_tape?: PoolCreateActiveTape | null;
}

export type CreatePoolResponse = CreatePoolEmptyResponse | PoolCreateStatusResponse;

export interface PoolPatch {
  name?: string;
  file_limit?: number;
  media_restriction?: string;
  mount_limit?: number;
  low_space_warning_enabled?: boolean;
  low_space_warning_threshold?: number;
  no_space_warning_enabled?: boolean;
}

export interface PoolUpdateChange extends Record<string, unknown> {
  kind: 'pool';
  id: string;
  revision: number;
  patch: PoolPatch;
  logical_library?: string;
}

export interface PoolDeleteChange extends Record<string, unknown> {
  kind: 'pool-delete';
  id: string;
  revision: number;
  logical_library?: string;
}

export interface LogicalLibraryOption {
  id: string;
  name: string;
  revision: number;
}

interface LogicalLibrariesListResponse {
  version?: number;
  library_serial?: string;
  namespace?: string;
  items?: LogicalLibraryOption[];
}

export interface PoolTapeSummaryItem {
  barcode: string;
  purpose?: TapePurpose | null;
  cleaning?: boolean | null;
  state?: string | null;
  status?: string | null;
  online?: boolean | null;
  offline?: boolean | null;
  blacklisted?: boolean | null;
  usable?: number | null;
  used?: number | null;
  available?: number | null;
  location_kind?: string | null;
}

export interface PoolTapesSummaryResponse {
  version?: number;
  library_serial: string;
  namespace: string;
  pool?: string | null;
  items: PoolTapeSummaryItem[];
  next: string | null;
}

export interface ListPoolsOptions {
  logicalLibrary?: string;
  after?: string;
  limit?: number;
  signal?: AbortSignal;
}

export function isTerminalPoolCreateStatus(status: PoolCreateStatus | string): boolean {
  return (
    status === 'succeeded' ||
    status === 'blocked' ||
    status === 'failed' ||
    status === 'cancelled'
  );
}

export function isPoolCreateStatusResponse(
  data: CreatePoolResponse | unknown,
): data is PoolCreateStatusResponse {
  if (!data || typeof data !== 'object') {
    return false;
  }
  const record = data as Record<string, unknown>;
  return typeof record.id === 'string' && typeof record.status === 'string';
}

export function buildUpdatePoolRequest(params: {
  library: string;
  namespace: string;
  epoch: number;
  operation?: string;
  poolId: string;
  revision: number;
  patch: PoolPatch;
  logicalLibrary?: string;
}): ManagementRequestEnvelope<PoolUpdateChange> {
  const change: PoolUpdateChange = {
    kind: 'pool',
    id: params.poolId,
    revision: params.revision,
    patch: params.patch,
  };
  if (params.logicalLibrary) {
    change.logical_library = params.logicalLibrary;
  }
  return buildManagementRequest({
    library: params.library,
    namespace: params.namespace,
    epoch: params.epoch,
    operation: params.operation,
    change,
  });
}

export function buildDeletePoolRequest(params: {
  library: string;
  namespace: string;
  epoch: number;
  operation?: string;
  poolId: string;
  revision: number;
  logicalLibrary?: string;
}): ManagementRequestEnvelope<PoolDeleteChange> {
  const change: PoolDeleteChange = {
    kind: 'pool-delete',
    id: params.poolId,
    revision: params.revision,
  };
  if (params.logicalLibrary) {
    change.logical_library = params.logicalLibrary;
  }
  return buildManagementRequest({
    library: params.library,
    namespace: params.namespace,
    epoch: params.epoch,
    operation: params.operation,
    change,
  });
}

export async function listPools(
  serial: string,
  namespace: string,
  options?: ListPoolsOptions,
): Promise<PoolListResponse> {
  const limit = options?.limit ?? 100;
  const query = new URLSearchParams({ limit: String(limit) });
  if (options?.after) {
    query.set('after', options.after);
  }
  const res = await apiRequest<PoolListResponse>(
    `/libraries/${encodeURIComponent(serial)}/admin/pools?${query.toString()}`,
    {
      namespace,
      logicalLibrary: options?.logicalLibrary,
      signal: options?.signal,
    },
  );
  return res.data;
}

/** Management views read each business scope with its own opaque cursor. */
export async function listLibraryPools(
  serial: string,
  namespace: string,
  logical: import('./logicalLibrariesApi').LogicalLibraryListResponse,
  signal?: AbortSignal,
  maxPages = 1000,
) {
  if (logical.library_serial !== serial || logical.namespace !== namespace ||
      !Array.isArray(logical.items) || logical.items.some((l) => !l.id || (l.library_serial && l.library_serial !== serial))) {
    throw Error('逻辑带库清单与带库目录不匹配');
  }
  const scopes = [...new Set(logical.items.map((l) => l.id))];
  if (!scopes.length && logical.logical_partitioning_enabled) {
    throw Error('已启用逻辑划分，尚无可查询的逻辑带库');
  }
  return listPoolScopes(serial, namespace, scopes.length ? scopes : [undefined], signal, maxPages);
}

export async function listPoolScopes(
  serial: string,
  namespace: string,
  scopes: ReadonlyArray<string | undefined>,
  signal?: AbortSignal,
  maxPages = 1000,
) {
  const pools = new Map<string, PoolRecord>();
  let pages = 0;
  for (const logicalLibrary of scopes) {
    const cursors = new Set<string>();
    let after: string | undefined;
    do {
      if (pages >= maxPages) return { items: [...pools.values()], truncated: true };
      const page = await listPools(serial, namespace, { logicalLibrary, after, limit: 100, signal });
      pages += 1;
      if (page.namespace !== namespace || page.library_serial !== serial ||
          (page.logical_library != null && page.logical_library !== logicalLibrary)) {
        throw Error('存储池清单与带库范围不匹配');
      }
      for (const pool of page.items) {
        const previous = pools.get(pool.id);
        if (!pool.id || (pool.library_serial && pool.library_serial !== serial) ||
            (pool.logical_library_id != null && pool.logical_library_id !== logicalLibrary) ||
            (previous && previous.logical_library_id !== logicalLibrary)) {
          throw Error('存储池归属已变化，请刷新后重试');
        }
        pools.set(pool.id, { ...pool, logical_library_id: logicalLibrary });
      }
      after = page.next || undefined;
      if (after) {
        if (cursors.has(after)) throw Error('存储池分页游标重复');
        cursors.add(after);
      }
    } while (after);
  }
  return { items: [...pools.values()], truncated: false };
}

export async function getPool(
  serial: string,
  namespace: string,
  selector: string,
  logicalLibrary?: string,
  options?: { signal?: AbortSignal },
): Promise<PoolDetailResponse> {
  const res = await apiRequest<PoolDetailResponse>(
    `/libraries/${encodeURIComponent(serial)}/admin/pools/${encodeURIComponent(selector)}`,
    {
      namespace,
      logicalLibrary,
      signal: options?.signal,
    },
  );
  return res.data;
}

export async function previewCreatePool(
  serial: string,
  namespace: string,
  payload: PoolCreatePreviewRequest,
  logicalLibrary?: string,
): Promise<PoolCreatePreviewResponse> {
  const res = await apiRequest<PoolCreatePreviewResponse>(
    `/libraries/${encodeURIComponent(serial)}/admin/pool-create/preview`,
    {
      method: 'POST',
      namespace,
      logicalLibrary,
      body: payload,
    },
  );
  return res.data;
}

export async function createPool(
  serial: string,
  namespace: string,
  payload: CreatePoolPayload,
  logicalLibrary?: string,
): Promise<ApiResponse<CreatePoolResponse>> {
  return apiRequest<CreatePoolResponse>(
    `/libraries/${encodeURIComponent(serial)}/admin/pools`,
    {
      method: 'POST',
      namespace,
      logicalLibrary,
      body: payload,
    },
  );
}

export async function getPoolCreateStatus(
  serial: string,
  namespace: string,
  id: string,
  logicalLibrary?: string,
  options?: { signal?: AbortSignal; silent?: boolean },
): Promise<PoolCreateStatusResponse> {
  const res = await apiRequest<PoolCreateStatusResponse>(
    `/libraries/${encodeURIComponent(serial)}/admin/pool-create/${encodeURIComponent(id)}`,
    {
      namespace,
      logicalLibrary,
      signal: options?.signal,
      silent: options?.silent,
    },
  );
  return res.data;
}

export async function updatePool(
  serial: string,
  namespace: string,
  poolId: string,
  requestEnvelope: ManagementRequestEnvelope<PoolUpdateChange>,
  logicalLibrary?: string,
): Promise<ApiResponse<ManagementTask>> {
  return apiRequest<ManagementTask>(
    `/libraries/${encodeURIComponent(serial)}/admin/pools/${encodeURIComponent(poolId)}`,
    {
      method: 'PATCH',
      namespace,
      logicalLibrary,
      body: requestEnvelope,
    },
  );
}

export async function deletePool(
  serial: string,
  namespace: string,
  poolId: string,
  requestEnvelope: ManagementRequestEnvelope<PoolDeleteChange>,
  logicalLibrary?: string,
): Promise<ApiResponse<ManagementTask>> {
  return apiRequest<ManagementTask>(
    `/libraries/${encodeURIComponent(serial)}/admin/pools/${encodeURIComponent(poolId)}`,
    {
      method: 'DELETE',
      namespace,
      logicalLibrary,
      body: requestEnvelope,
    },
  );
}

export async function listLogicalLibraryOptions(
  serial: string,
  namespace: string,
  signal?: AbortSignal,
): Promise<LogicalLibraryOption[]> {
  const res = await apiRequest<LogicalLibrariesListResponse>(
    `/libraries/${encodeURIComponent(serial)}/admin/logical-libraries`,
    {
      namespace,
      signal,
      silent: true,
    },
  );
  return res.data?.items ?? [];
}

export async function listPoolTapesSummary(
  serial: string,
  namespace: string,
  poolId: string,
  options?: { limit?: number; signal?: AbortSignal },
): Promise<PoolTapesSummaryResponse> {
  const limit = options?.limit ?? 100;
  const query = new URLSearchParams({ limit: String(limit) });
  const res = await apiRequest<PoolTapesSummaryResponse>(
    `/libraries/${encodeURIComponent(serial)}/admin/pools/${encodeURIComponent(poolId)}/tapes?${query.toString()}`,
    {
      namespace,
      signal: options?.signal,
      silent: true,
    },
  );
  return res.data;
}

export interface PoolCapacityStats {
  memberCount: number;
  validCount: number;
  coverageLabel: string;
  totalUsable: number | null;
  totalUsed: number | null;
  totalAvailable: number | null;
}

/**
 * Computes capacity stats for a pool's member tapes.
 * Excludes cleaning tapes. Only sums data tapes with valid finite usable capacity (AC08).
 */
export function computePoolCapacityStats(tapes: PoolTapeSummaryItem[]): PoolCapacityStats {
  const dataTapes = tapes.filter(
    (t) => t.purpose !== 'cleaning' && t.cleaning !== true,
  );
  const memberCount = dataTapes.length;
  let validCount = 0;
  let totalUsable = 0;
  let totalUsed = 0;
  let totalAvailable = 0;

  for (const t of dataTapes) {
    const hasUsable =
      typeof t.usable === 'number' && Number.isFinite(t.usable) && t.usable > 0;
    if (!hasUsable) {
      continue;
    }
    const usable = t.usable as number;
    const used =
      typeof t.used === 'number' && Number.isFinite(t.used) && t.used >= 0 ? t.used : 0;
    const available =
      typeof t.available === 'number' && Number.isFinite(t.available) && t.available >= 0
        ? t.available
        : Math.max(0, usable - used);

    validCount += 1;
    totalUsable += usable;
    totalUsed += used;
    totalAvailable += available;
  }

  return {
    memberCount,
    validCount,
    coverageLabel: `${validCount}/${memberCount}`,
    totalUsable: validCount > 0 ? totalUsable : null,
    totalUsed: validCount > 0 ? totalUsed : null,
    totalAvailable: validCount > 0 ? totalAvailable : null,
  };
}

export interface PoolDiffItem {
  field: string;
  label: string;
  before: string;
  after: string;
}

export function computePoolDiff(
  original: PoolRecord,
  draft: { name: string; file_limit: number; policy: PoolPolicy },
): PoolDiffItem[] {
  const diffs: PoolDiffItem[] = [];
  const trimmedName = draft.name.trim();
  if (trimmedName && trimmedName !== original.name) {
    diffs.push({
      field: 'name',
      label: '磁带池名称',
      before: original.name,
      after: trimmedName,
    });
  }
  if (draft.file_limit !== original.file_limit) {
    diffs.push({
      field: 'file_limit',
      label: '文件数上限',
      before: String(original.file_limit),
      after: String(draft.file_limit),
    });
  }
  const trimmedMedia = draft.policy.media_restriction.trim();
  if (trimmedMedia !== original.policy.media_restriction) {
    diffs.push({
      field: 'media_restriction',
      label: '介质限制',
      before: original.policy.media_restriction,
      after: trimmedMedia,
    });
  }
  if (draft.policy.mount_limit !== original.policy.mount_limit) {
    diffs.push({
      field: 'mount_limit',
      label: '挂载限制',
      before: String(original.policy.mount_limit),
      after: String(draft.policy.mount_limit),
    });
  }
  if (draft.policy.low_space_warning_enabled !== original.policy.low_space_warning_enabled) {
    diffs.push({
      field: 'low_space_warning_enabled',
      label: '低空间提醒',
      before: original.policy.low_space_warning_enabled ? '开启' : '关闭',
      after: draft.policy.low_space_warning_enabled ? '开启' : '关闭',
    });
  }
  if (draft.policy.low_space_warning_threshold !== original.policy.low_space_warning_threshold) {
    diffs.push({
      field: 'low_space_warning_threshold',
      label: '低空间阈值 (GiB)',
      before: String(original.policy.low_space_warning_threshold),
      after: String(draft.policy.low_space_warning_threshold),
    });
  }
  if (draft.policy.no_space_warning_enabled !== original.policy.no_space_warning_enabled) {
    diffs.push({
      field: 'no_space_warning_enabled',
      label: '无空间提醒',
      before: original.policy.no_space_warning_enabled ? '开启' : '关闭',
      after: draft.policy.no_space_warning_enabled ? '开启' : '关闭',
    });
  }
  return diffs;
}

export interface CrossLibraryPoolsTarget {
  library_serial: string;
  namespace: string;
}

export interface CrossLibraryPoolsResult {
  items: PoolRecord[];
  loadedLibraries: string[];
  failedLibraries: Array<{ library_serial: string; error: unknown }>;
}

export async function listPoolsAcrossLibraries(
  targets: CrossLibraryPoolsTarget[],
  options?: { limit?: number; signal?: AbortSignal },
): Promise<CrossLibraryPoolsResult> {
  const settled = await Promise.allSettled(
    targets.map((target) =>
      listPools(target.library_serial, target.namespace, {
        limit: options?.limit ?? 100,
        signal: options?.signal,
      }).then((res) => ({
        serial: target.library_serial,
        res,
      })),
    ),
  );

  const items: PoolRecord[] = [];
  const loadedLibraries: string[] = [];
  const failedLibraries: Array<{ library_serial: string; error: unknown }> = [];

  settled.forEach((result, idx) => {
    const serial = targets[idx].library_serial;
    if (result.status === 'fulfilled') {
      loadedLibraries.push(serial);
      const tagged = (result.value.res.items ?? []).map((pool) => ({
        ...pool,
        library_serial: pool.library_serial || serial,
      }));
      items.push(...tagged);
    } else {
      failedLibraries.push({ library_serial: serial, error: result.reason });
    }
  });

  return { items, loadedLibraries, failedLibraries };
}

interface ReplicatedPoolEnvelope {
  replicated_pool?: ReplicatedPoolRecord;
  pool?: ReplicatedPoolRecord;
}

export async function getReplicatedPool(
  id: string,
  signal?: AbortSignal,
): Promise<ReplicatedPoolRecord> {
  const res = await apiRequest<ReplicatedPoolRecord | ReplicatedPoolEnvelope>(
    `/admin/replicated-pools/${encodeURIComponent(id)}`,
    {
      method: 'GET',
      signal,
    },
  );
  const data = res.data;
  if (data && typeof data === 'object') {
    if ('replicated_pool' in data && data.replicated_pool) {
      return data.replicated_pool;
    }
    if ('pool' in data && data.pool) {
      return data.pool;
    }
  }
  return data as ReplicatedPoolRecord;
}

const POOL_CREATE_RECEIPTS_KEY = previewPrefix + 'tv_pool_create_receipts_v1';
const REPLICATED_POOL_RECEIPTS_KEY = previewPrefix + 'tv_replicated_pool_receipts_v1';

export interface SavedPoolCreateReceipt {
  id: string;
  name: string;
  library_serial: string;
  logical_library?: string | null;
  status: string;
  created_at: string;
}

export function loadPoolCreateReceipts(storage?: Storage): SavedPoolCreateReceipt[] {
  const store = storage ?? (typeof window !== 'undefined' ? window.sessionStorage : undefined);
  if (!store) {
    return [];
  }
  try {
    const raw = store.getItem(POOL_CREATE_RECEIPTS_KEY);
    if (!raw) {
      return [];
    }
    const parsed = JSON.parse(raw);
    return Array.isArray(parsed) ? (parsed as SavedPoolCreateReceipt[]) : [];
  } catch {
    return [];
  }
}

export function savePoolCreateReceipt(
  receipt: SavedPoolCreateReceipt,
  storage?: Storage,
): SavedPoolCreateReceipt[] {
  const store = storage ?? (typeof window !== 'undefined' ? window.sessionStorage : undefined);
  const existing = loadPoolCreateReceipts(store).filter((r) => r.id !== receipt.id);
  const next = [receipt, ...existing].slice(0, 20);
  if (store) {
    try {
      store.setItem(POOL_CREATE_RECEIPTS_KEY, JSON.stringify(next));
    } catch {
      // Ignore storage quota errors
    }
  }
  return next;
}

export function loadReplicatedPoolReceipts(storage?: Storage): ReplicatedPoolRecord[] {
  const store = storage ?? (typeof window !== 'undefined' ? window.sessionStorage : undefined);
  if (!store) {
    return [];
  }
  try {
    const raw = store.getItem(REPLICATED_POOL_RECEIPTS_KEY);
    if (!raw) {
      return [];
    }
    const parsed = JSON.parse(raw);
    return Array.isArray(parsed) ? (parsed as ReplicatedPoolRecord[]) : [];
  } catch {
    return [];
  }
}

export function saveReplicatedPoolReceipt(
  record: ReplicatedPoolRecord,
  storage?: Storage,
): ReplicatedPoolRecord[] {
  const store = storage ?? (typeof window !== 'undefined' ? window.sessionStorage : undefined);
  const existing = loadReplicatedPoolReceipts(store).filter((r) => r.id !== record.id);
  const next = [record, ...existing].slice(0, 20);
  if (store) {
    try {
      store.setItem(REPLICATED_POOL_RECEIPTS_KEY, JSON.stringify(next));
    } catch {
      // Ignore storage quota errors
    }
  }
  return next;
}
