import { apiRequest } from './http';
import type { ApiResponse } from './http';
import { buildManagementRequest } from './tasksApi';
import type { ManagementRequestEnvelope, ManagementTask } from './tasksApi';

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
