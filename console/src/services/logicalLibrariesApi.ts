import { apiRequest } from './http';
import type { SubmitStatefulActionParams } from './pendingIntents';
import type { InventoryState, LibrarySummary } from './types';

export interface LogicalLibraryResources {
  drives: string[];
  storage_slots: number[];
  /**
   * Shared I/E rule (AC13, AC16): logical libraries never allocate I/E slots.
   * Creation uses an empty list. Preserve any legacy allocation on replacement.
   */
  ie_slots?: number[];
}

export interface LogicalLibraryPoolRef {
  id?: string;
  name?: string;
}

export interface LogicalLibraryRecord {
  version: number;
  id: string;
  name: string;
  revision: number;
  resources: LogicalLibraryResources;
  library_serial?: string;
  pool_count?: number;
  pools?: LogicalLibraryPoolRef[];
  conflict_summary?: string | null;
  conflicts?: string[] | null;
  reconciliation?: Record<string, unknown> | null;
}

export interface LogicalLibraryEligibilityMap {
  drives?: string[];
  storage_slots?: number[];
}

export interface LogicalLibraryIneligibleReasons {
  drives?: Record<string, string>;
  storage_slots?: Record<string, string>;
}

export interface LogicalLibraryListResponse {
  creation_blocked_reason?: string | null;
  version: number;
  library_serial: string;
  namespace: string;
  items: LogicalLibraryRecord[];
  inventory?: Record<string, unknown> | null;
  inventory_state?: InventoryState;
  inventory_collected_at?: string | null;
  logical_partitioning_enabled?: boolean | null;
  unallocated_resources?: LogicalLibraryResources | null;
  eligible_resources?: LogicalLibraryEligibilityMap | null;
  ineligible_reasons?: LogicalLibraryIneligibleReasons | null;
}

export interface LogicalLibraryDetailResponse {
  version: number;
  library_serial: string;
  namespace: string;
  logical_library: LogicalLibraryRecord;
  inventory?: Record<string, unknown> | null;
  inventory_state?: InventoryState;
  inventory_collected_at?: string | null;
  unallocated_resources?: LogicalLibraryResources | null;
  reconciliation?: Record<string, unknown> | null;
}

export interface CreateLogicalLibraryPayload {
  version?: 1;
  id: string;
  name: string;
  resources: {
    drives: string[];
    storage_slots: number[];
    ie_slots?: number[];
  };
}

export interface CreateLogicalLibraryResponse {
  version: number;
  library_serial: string;
  namespace: string;
  logical_library: LogicalLibraryRecord;
}

export interface LogicalLibraryReplacement {
  name: string;
  resources: {
    drives: string[];
    storage_slots: number[];
    ie_slots?: number[];
  };
}

export interface ReplaceLogicalLibraryPayload {
  version?: 1;
  revision: number;
  operation: string;
  replacement: LogicalLibraryReplacement;
}

export interface DeleteLogicalLibraryPayload {
  version?: 1;
  revision: number;
  operation: string;
  replacement?: null;
}

export interface LogicalLibraryChangeReceipt {
  version: number;
  library_serial: string;
  namespace: string;
  operation: string;
  deleted: boolean;
  logical_library: LogicalLibraryRecord;
  fingerprint: string;
}

export interface LogicalLibraryActivationReceipt {
  version?: number;
  library_serial: string;
  namespace: string;
  operation: string;
  release?: string | null;
  status: string;
  logical_library?: LogicalLibraryRecord | null;
  plan_sha256?: string | null;
  [key: string]: unknown;
}

export function logicalLibrariesBasePath(serial: string): string {
  return `/libraries/${encodeURIComponent(serial)}/admin/logical-libraries`;
}

export function logicalLibraryItemPath(serial: string, selector: string): string {
  return `${logicalLibrariesBasePath(serial)}/${encodeURIComponent(selector)}`;
}

export function logicalLibraryChangePath(serial: string, id: string, operation: string): string {
  return `${logicalLibraryItemPath(serial, id)}/changes/${encodeURIComponent(operation)}`;
}

export function logicalLibraryActivationPath(serial: string, operation: string): string {
  return `${logicalLibrariesBasePath(serial)}/activation/${encodeURIComponent(operation)}`;
}

type LogicalInventoryStatus = Pick<LogicalLibraryListResponse, 'inventory_state' | 'inventory'>;

export function hasCurrentLogicalInventory(data?: LogicalInventoryStatus | null): boolean {
  const states = [data?.inventory_state, data?.inventory?.status].filter((state) => state != null);
  return states.length > 0 && states.every((state) => state === 'current');
}

export function resolveInventoryState(
  listData?: Pick<
    LogicalLibraryListResponse,
    'inventory_state' | 'inventory' | 'inventory_collected_at' | 'unallocated_resources'
  > | null,
  librarySummary?: Pick<
    LibrarySummary,
    'inventory_state' | 'inventory_collected_at' | 'inventory_observation' | 'inventory'
  > | null,
): InventoryState {
  if (listData?.inventory_state != null || listData?.inventory?.status != null) {
    if (hasCurrentLogicalInventory(listData))
      return librarySummary?.inventory_state === 'stale' ? 'stale' : 'current';
    return [listData.inventory_state, listData.inventory?.status].includes('stale') ? 'stale' : 'uncollected';
  }
  if (librarySummary?.inventory_state) {
    return librarySummary.inventory_state;
  }
  const hasObserved = Boolean(
    listData?.inventory_collected_at ||
      (listData?.inventory && typeof listData.inventory.observed_at === 'string') ||
      listData?.unallocated_resources ||
      librarySummary?.inventory_collected_at ||
      librarySummary?.inventory_observation?.observed_at ||
      librarySummary?.inventory?.observed_at,
  );
  return hasObserved ? 'current' : 'uncollected';
}

export function resolveInventoryCollectedAt(
  listData?: Pick<LogicalLibraryListResponse, 'inventory_collected_at' | 'inventory'> | null,
  librarySummary?: Pick<
    LibrarySummary,
    'inventory_collected_at' | 'inventory_observation' | 'inventory'
  > | null,
): string | null {
  if (listData?.inventory_collected_at) {
    return listData.inventory_collected_at;
  }
  if (listData?.inventory && typeof listData.inventory.observed_at === 'string') {
    return listData.inventory.observed_at;
  }
  if (librarySummary?.inventory_collected_at) {
    return librarySummary.inventory_collected_at;
  }
  if (librarySummary?.inventory_observation?.observed_at) {
    return librarySummary.inventory_observation.observed_at;
  }
  if (librarySummary?.inventory?.observed_at) {
    return librarySummary.inventory.observed_at;
  }
  return null;
}

export function extractConflictSummary(record: LogicalLibraryRecord): string | null {
  if (typeof record.conflict_summary === 'string' && record.conflict_summary.trim()) {
    return record.conflict_summary.trim();
  }
  if (Array.isArray(record.conflicts) && record.conflicts.length > 0) {
    return record.conflicts.filter((c) => typeof c === 'string' && c.trim()).join('；') || null;
  }
  if (record.reconciliation && typeof record.reconciliation === 'object') {
    const rec = record.reconciliation;
    if (typeof rec.summary === 'string' && rec.summary.trim()) {
      return rec.summary.trim();
    }
    if (typeof rec.reason === 'string' && rec.reason.trim()) {
      return rec.reason.trim();
    }
    if (typeof rec.status === 'string' && rec.status.trim() && rec.status !== 'ok') {
      return '存在资源对账差异，请核对已分配资源';
    }
    if (Object.keys(rec).length > 0) {
      return '存在资源对账差异，请核对已分配资源';
    }
  }
  return null;
}

export function getLogicalLibraryPoolCount(record: LogicalLibraryRecord): number | null {
  if (typeof record.pool_count === 'number' && Number.isFinite(record.pool_count)) {
    return record.pool_count;
  }
  if (Array.isArray(record.pools)) {
    return record.pools.length;
  }
  return null;
}

export async function listLogicalLibraries(
  serial: string,
  namespace: string,
  signal?: AbortSignal,
): Promise<LogicalLibraryListResponse> {
  const res = await apiRequest<LogicalLibraryListResponse>(logicalLibrariesBasePath(serial), {
    method: 'GET',
    namespace,
    signal,
  });
  return res.data;
}

export async function getLogicalLibrary(
  serial: string,
  namespace: string,
  selector: string,
  signal?: AbortSignal,
): Promise<LogicalLibraryDetailResponse> {
  const res = await apiRequest<LogicalLibraryDetailResponse>(
    logicalLibraryItemPath(serial, selector),
    {
      method: 'GET',
      namespace,
      signal,
    },
  );
  return res.data;
}

/**
 * Shared I/E rule (AC13, AC16): always submit `ie_slots: []` so logical
 * libraries only partition drives and storage slots.
 */
export function buildCreateLogicalLibraryBody(payload: CreateLogicalLibraryPayload) {
  return {
    version: 1 as const,
    id: payload.id,
    name: payload.name,
    resources: {
      drives: [...payload.resources.drives],
      storage_slots: [...payload.resources.storage_slots],
      ie_slots: [] as number[],
    },
  };
}

export async function createLogicalLibrary(
  serial: string,
  namespace: string,
  payload: CreateLogicalLibraryPayload,
): Promise<CreateLogicalLibraryResponse> {
  const res = await apiRequest<CreateLogicalLibraryResponse>(logicalLibrariesBasePath(serial), {
    method: 'POST',
    namespace,
    body: buildCreateLogicalLibraryBody(payload),
  });
  return res.data;
}

/**
 * Preserve legacy I/E ownership until the catalog explicitly migrates it.
 */
export function buildReplaceLogicalLibraryBody(payload: ReplaceLogicalLibraryPayload) {
  return {
    version: 1 as const,
    revision: payload.revision,
    operation: payload.operation,
    replacement: {
      name: payload.replacement.name,
      resources: {
        drives: [...payload.replacement.resources.drives],
        storage_slots: [...payload.replacement.resources.storage_slots],
        ie_slots: [...(payload.replacement.resources.ie_slots ?? [])],
      },
    },
  };
}

export async function replaceLogicalLibrary(
  serial: string,
  namespace: string,
  id: string,
  payload: ReplaceLogicalLibraryPayload,
): Promise<LogicalLibraryChangeReceipt> {
  const res = await apiRequest<LogicalLibraryChangeReceipt>(logicalLibraryItemPath(serial, id), {
    method: 'PATCH',
    namespace,
    body: buildReplaceLogicalLibraryBody(payload),
  });
  return res.data;
}

export function buildDeleteLogicalLibraryBody(payload: DeleteLogicalLibraryPayload) {
  return {
    version: 1 as const,
    revision: payload.revision,
    operation: payload.operation,
    replacement: null,
  };
}

export async function deleteLogicalLibrary(
  serial: string,
  namespace: string,
  id: string,
  payload: DeleteLogicalLibraryPayload,
): Promise<LogicalLibraryChangeReceipt> {
  const res = await apiRequest<LogicalLibraryChangeReceipt>(logicalLibraryItemPath(serial, id), {
    method: 'DELETE',
    namespace,
    body: buildDeleteLogicalLibraryBody(payload),
  });
  return res.data;
}

export async function getLogicalLibraryChangeStatus(
  serial: string,
  namespace: string,
  id: string,
  operation: string,
  signal?: AbortSignal,
): Promise<LogicalLibraryChangeReceipt> {
  const res = await apiRequest<LogicalLibraryChangeReceipt>(
    logicalLibraryChangePath(serial, id, operation),
    {
      method: 'GET',
      namespace,
      signal,
    },
  );
  return res.data;
}

export async function getLogicalLibraryActivationStatus(
  serial: string,
  namespace: string,
  operation: string,
  signal?: AbortSignal,
): Promise<LogicalLibraryActivationReceipt> {
  const res = await apiRequest<LogicalLibraryActivationReceipt>(
    logicalLibraryActivationPath(serial, operation),
    {
      method: 'GET',
      namespace,
      signal,
    },
  );
  return res.data;
}

export function buildCreateLogicalLibraryAction(
  serial: string,
  namespace: string,
  payload: CreateLogicalLibraryPayload,
): SubmitStatefulActionParams {
  return {
    operation: payload.id,
    librarySerial: serial,
    namespace,
    kind: 'logical-library-create',
    summary: `创建逻辑带库 ${payload.name}`,
    method: 'POST',
    path: logicalLibrariesBasePath(serial),
    body: buildCreateLogicalLibraryBody(payload),
    statusPath: logicalLibraryItemPath(serial, payload.id),
  };
}

export function buildReplaceLogicalLibraryAction(
  serial: string,
  namespace: string,
  id: string,
  payload: ReplaceLogicalLibraryPayload,
): SubmitStatefulActionParams {
  return {
    operation: payload.operation,
    librarySerial: serial,
    namespace,
    kind: 'logical-library-replace',
    summary: `更新逻辑带库 ${payload.replacement.name}`,
    method: 'PATCH',
    path: logicalLibraryItemPath(serial, id),
    body: buildReplaceLogicalLibraryBody(payload),
    statusPath: logicalLibraryChangePath(serial, id, payload.operation),
  };
}

export function buildDeleteLogicalLibraryAction(
  serial: string,
  namespace: string,
  id: string,
  name: string,
  payload: DeleteLogicalLibraryPayload,
): SubmitStatefulActionParams {
  return {
    operation: payload.operation,
    librarySerial: serial,
    namespace,
    kind: 'logical-library-delete',
    summary: `删除逻辑带库 ${name}`,
    method: 'DELETE',
    path: logicalLibraryItemPath(serial, id),
    body: buildDeleteLogicalLibraryBody(payload),
    statusPath: logicalLibraryChangePath(serial, id, payload.operation),
  };
}
