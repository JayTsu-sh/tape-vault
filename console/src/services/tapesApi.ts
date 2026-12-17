import { listPoolScopes } from './poolsApi';
import { mockMode } from './mockMode';
import type { TapePresence, TapePurpose } from './types';
import { apiRequest } from './http';
import type { SubmitStatefulActionParams } from './pendingIntents';
import { buildManagementRequest, generateOperationUuid } from './tasksApi';
import type { ManagementRequestEnvelope } from './tasksApi';

export type CapacityUnit = 'decimal' | 'binary';

export type TapeDestination = 'homeslot' | 'ieslot';

export interface TapePoolSummary {
  logical_library_id?: string | null;
  id: string;
  name: string;
  library_serial?: string;
  file_limit?: number;
  revision?: number;
}

export interface TapeLogicalLibrarySummary {
  id: string;
  name: string;
  revision?: number;
  resources?: {
    drives?: string[];
    storage_slots?: number[];
    ie_slots?: number[];
  };
}

export interface TapeAssignment {
  library?: string;
  namespace?: string;
  pool: string;
  barcode: string;
  volume: string;
  revision: number;
  online?: boolean;
  blacklisted?: boolean;
  offline_message?: string | null;
}

export interface EnrichedTape {
  media_group?:string;
  storage_pool?:string;
  barcode: string;
  tapeid?: string | null;
  library?: string | null;
  library_serial?: string | null;
  namespace?: string | null;
  pool_id?: string | null;
  pool_name?: string | null;
  poolname?: string | null;
  pool?: TapePoolSummary | null;
  volume_uuid?: string | null;
  assignment?: TapeAssignment | null;
  presence?: string | null;
  status?: string | null;
  state?: string | null;
  online?: boolean | null;
  offline?: boolean | null;
  blacklisted?: boolean | null;
  offline_message?: string | null;
  cleaning?: boolean | null;
  cleaning_source?: string | null;
  purpose?: TapePurpose | null;
  media_type?: string | null;
  disabled_reason?: string | null;
  logical_library_id?: string | null;
  logical_library_name?: string | null;
  location?: Record<string, unknown> | null;
  location_kind?: string | null;
  address?: number | null;
  usable?: number | null;
  used?: number | null;
  available?: number | null;
  capacity_unit?: string | null;
  capacity_source?: string | null;
  reclaimable?: number | null;
  reclaimable_unit?: string | null;
  reclaimable_bytes?: number | null;
  live_bytes?: number | null;
  live_data_objects?: number | null;
  statistics?: Record<string, unknown> | null;
  monitor?: Record<string, unknown> | null;
  library_monitor?: Record<string, unknown> | null;
  observation?: Record<string, unknown> | null;
  inventory_observation?: Record<string, unknown> | null;
  task_id?: string | null;
  task_progress?: Record<string, unknown> | null;
}

export interface TapeListResponse {
  version?: number;
  library_serial: string;
  namespace: string;
  owner_epoch?: number | null;
  inventory_available?: boolean;
  pool?: string | null;
  items: EnrichedTape[];
  next: string | null;
}

export interface SingleTapeResponse {
  version?: number;
  library_serial: string;
  namespace: string;
  tape: EnrichedTape;
}

export interface TapePolicyResponse {
  library_serial: string;
  namespace: string;
  kind: 'tape';
  target: string;
  policy: Record<string, unknown>;
}

export interface FilterPoolsResponse {
  library_serial: string;
  namespace: string;
  logical_library?: string;
  items: TapePoolSummary[];
  next: string | null;
}

export interface FilterLogicalLibrariesResponse {
  version?: number;
  library_serial: string;
  namespace: string;
  items: TapeLogicalLibrarySummary[];
}

export interface ListTapesOptions {
  logicalLibrary?: string;
  pool?: string;
  limit?: number;
  after?: string;
  signal?: AbortSignal;
}

export interface ListPoolTapesOptions {
  logicalLibrary?: string;
  limit?: number;
  after?: string;
  signal?: AbortSignal;
}

/**
 * URL-safe Base64 without padding (RFC 4648 Section 5, matching Rust URL_SAFE_NO_PAD).
 */
export function encodeBase64UrlNoPad(input: string): string {
  const bytes =
    typeof TextEncoder !== 'undefined'
      ? new TextEncoder().encode(input)
      : Uint8Array.from(unescape(encodeURIComponent(input)), (ch) => ch.charCodeAt(0));
  let binary = '';
  for (let i = 0; i < bytes.length; i += 1) {
    binary += String.fromCharCode(bytes[i]);
  }
  const base64 =
    typeof btoa === 'function' ? btoa(binary) : Buffer.from(bytes).toString('base64');
  return base64.replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
}

const DECIMAL_UNITS = ['B', 'KB', 'MB', 'GB', 'TB', 'PB'] as const;
const BINARY_UNITS = ['B', 'KiB', 'MiB', 'GiB', 'TiB', 'PiB'] as const;

export function formatCapacityBytes(
  bytes: number | null | undefined,
  unit: CapacityUnit = 'decimal',
): string {
  if (bytes === null || bytes === undefined || !Number.isFinite(bytes)) {
    return '-';
  }
  if (bytes === 0) {
    return '0 B';
  }
  const sign = bytes < 0 ? '-' : '';
  const abs = Math.abs(bytes);
  const base = unit === 'binary' ? 1024 : 1000;
  const units = unit === 'binary' ? BINARY_UNITS : DECIMAL_UNITS;

  let idx = 0;
  let value = abs;
  while (value >= base && idx < units.length - 1) {
    value /= base;
    idx += 1;
  }
  if (idx === 0) {
    return `${sign}${Math.round(value)} B`;
  }
  return `${sign}${value.toFixed(2)} ${units[idx]}`;
}

export function formatCapacityDisplay(
  bytes: number | null | undefined,
  unit: CapacityUnit = 'decimal',
): string {
  if (bytes === null || bytes === undefined || !Number.isFinite(bytes)) {
    return '—';
  }
  return formatCapacityBytes(bytes, unit);
}

export function getTapeLibrarySerial(
  tape: EnrichedTape,
  fallbackLibrary?: string | null,
): string {
  return (
    tape.library_serial ||
    tape.library ||
    tape.assignment?.library ||
    tape.pool?.library_serial ||
    fallbackLibrary ||
    ''
  );
}

export function getTapeRowKey(tape: EnrichedTape, fallbackLibrary?: string | null): string {
  const serial = getTapeLibrarySerial(tape, fallbackLibrary) || 'unknown';
  return `${serial}:${tape.barcode}`;
}

export function resolveTapePurpose(tape: EnrichedTape): TapePurpose {
  if (tape.purpose === 'cleaning' || tape.cleaning === true) {
    return 'cleaning';
  }
  return 'data';
}

export function resolveTapePresence(tape: EnrichedTape): TapePresence {
  const raw = (tape.presence ?? '').toLowerCase();
  if (raw === 'observed' || raw === 'present') {
    return 'observed';
  }
  if (raw === 'not_observed' || raw === 'missing' || raw === 'absent') {
    return 'not_observed';
  }
  return 'unknown';
}

export type NormalizedTapeLocationKind = 'homeslot' | 'ieslot' | 'drive' | 'robot' | 'unknown';

export function resolveTapeLocationKind(tape: EnrichedTape): NormalizedTapeLocationKind {
  const raw =
    (typeof tape.location_kind === 'string' && tape.location_kind) ||
    (tape.location && typeof tape.location.kind === 'string' ? tape.location.kind : '');
  const normalized = raw.toLowerCase();
  if (normalized === 'homeslot' || normalized === 'slot' || normalized === 'storage_slot') {
    return 'homeslot';
  }
  if (normalized === 'ieslot' || normalized === 'shared_ie' || normalized === 'ie_slot') {
    return 'ieslot';
  }
  if (normalized === 'drive') {
    return 'drive';
  }
  if (normalized === 'robot' || normalized === 'gripper') {
    return 'robot';
  }
  return 'unknown';
}

export function resolveTapeLocationAddress(tape: EnrichedTape): number | null {
  if (typeof tape.address === 'number' && Number.isFinite(tape.address)) {
    return tape.address;
  }
  if (tape.location) {
    if (typeof tape.location.slot_number === 'number' && Number.isFinite(tape.location.slot_number)) {
      return tape.location.slot_number;
    }
    if (typeof tape.location.address === 'number' && Number.isFinite(tape.location.address)) {
      return tape.location.address;
    }
  }
  return null;
}

export function isTapeInSharedIe(tape: EnrichedTape): boolean {
  return resolveTapeLocationKind(tape) === 'ieslot';
}

export function resolveTapeLogicalLibraryId(tape: EnrichedTape): string | null {
  return tape.logical_library_id ?? null;
}

export function resolveTapeLogicalLibraryName(tape: EnrichedTape): string | null {
  return tape.logical_library_name ?? null;
}

export function isTapeOwnedByOtherLogicalLibrary(
  tape: EnrichedTape,
  activeLogicalLibraryId?: string | null,
  activeLogicalLibraryPoolIds?: ReadonlySet<string> | null,
): boolean {
  if (!activeLogicalLibraryId) {
    return false;
  }
  const explicitLl = resolveTapeLogicalLibraryId(tape);
  if (explicitLl) {
    return explicitLl !== activeLogicalLibraryId;
  }
  const poolId = resolveTapePoolId(tape);
  return poolId ? !activeLogicalLibraryPoolIds?.has(poolId) : isTapeInSharedIe(tape);
}

export interface CrossLibraryTapesTarget {
  library_serial: string;
  namespace: string;
}

export interface CrossLibraryTapesResult {
  items: EnrichedTape[];
  loadedLibraries: string[];
  failedLibraries: Array<{ library_serial: string; error: unknown }>;
  hasMore: boolean;
  nextByLibrary: Record<string, string>;
}

export async function listTapesAcrossLibraries(
  targets: CrossLibraryTapesTarget[],
  options?: { limit?: number; signal?: AbortSignal; after?: Record<string, string> },
): Promise<CrossLibraryTapesResult> {
  const key = (target: CrossLibraryTapesTarget) => JSON.stringify([target.library_serial, target.namespace]);
  const selected = targets.filter((target) => !options?.after || options.after[key(target)]);
  const settled = await Promise.allSettled(
    selected.map((target) =>
      listLibraryTapes(target.library_serial, target.namespace, {
        limit: options?.limit ?? 100,
        after: options?.after?.[key(target)],
        signal: options?.signal,
      }).then((res) => ({
        serial: target.library_serial,
        res,
      })),
    ),
  );

  const items: EnrichedTape[] = [];
  const loadedLibraries: string[] = [];
  const failedLibraries: Array<{ library_serial: string; error: unknown }> = [];
  const nextByLibrary: Record<string, string> = {};
  const seen = new Set<string>();

  settled.forEach((result, idx) => {
    const target = selected[idx];
    const serial = target.library_serial;
    const scope = key(target);
    if (result.status === 'fulfilled') {
      loadedLibraries.push(serial);
      const page = result.value.res;
      if (page.library_serial !== serial || page.namespace !== target.namespace ||
          !Array.isArray(page.items) || page.items.some((item) =>
            !item?.barcode || [item.library_serial, item.library, item.assignment?.library]
              .some((value) => value != null && value !== serial) ||
            [item.namespace, item.assignment?.namespace].some((value) => value != null && value !== target.namespace) ||
            (item.assignment?.barcode != null && item.assignment.barcode !== item.barcode) ||
            new Set([item.pool_id, item.pool?.id, item.assignment?.pool].filter((id) => id != null)).size > 1,
          ) || (page.next && page.next === options?.after?.[scope])) {
        loadedLibraries.pop();
        failedLibraries.push({ library_serial: serial, error: Error('磁带分页范围或游标无效') });
        return;
      }
      if (page.next) nextByLibrary[scope] = page.next;
      for (const item of page.items) {
        const identity = JSON.stringify([scope, item.barcode]);
        if (seen.has(identity)) continue;
        seen.add(identity);
        items.push({ ...item, library_serial: serial, namespace: target.namespace });
      }
    } else {
      failedLibraries.push({ library_serial: serial, error: result.reason });
    }
  });

  return { items, loadedLibraries, failedLibraries, nextByLibrary, hasMore: Object.keys(nextByLibrary).length > 0 };
}

export function resolveTapePoolId(tape: EnrichedTape): string | null {
  return tape.pool_id ?? tape.assignment?.pool ?? tape.pool?.id ?? null;
}

export function resolveTapePoolName(tape: EnrichedTape): string | null {
  return tape.pool_name ?? tape.poolname ?? tape.pool?.name ?? null;
}

export function resolveTapeVolumeUuid(tape: EnrichedTape): string | null {
  return tape.volume_uuid ?? tape.assignment?.volume ?? null;
}

export function resolveTapeRevision(tape: EnrichedTape): number | null {
  if (typeof tape.assignment?.revision === 'number' && tape.assignment.revision >= 1) {
    return tape.assignment.revision;
  }
  return null;
}

export async function listLibraryTapes(
  serial: string,
  namespace: string,
  options?: ListTapesOptions,
): Promise<TapeListResponse> {
  const query = new URLSearchParams();
  if (options?.pool) {
    query.set('pool', options.pool);
  }
  if (options?.limit !== undefined) {
    query.set('limit', String(options.limit));
  }
  if (options?.after) {
    query.set('after', options.after);
  }
  const qs = query.toString();
  const path = `/libraries/${encodeURIComponent(serial)}/admin/tapes${qs ? `?${qs}` : ''}`;
  const res = await apiRequest<TapeListResponse>(path, {
    namespace,
    logicalLibrary: options?.logicalLibrary,
    signal: options?.signal,
  });
  return res.data;
}

export async function listPoolTapes(
  serial: string,
  namespace: string,
  pool: string,
  options?: ListPoolTapesOptions,
): Promise<TapeListResponse> {
  const query = new URLSearchParams();
  if (options?.limit !== undefined) {
    query.set('limit', String(options.limit));
  }
  if (options?.after) {
    query.set('after', options.after);
  }
  const qs = query.toString();
  const path = `/libraries/${encodeURIComponent(serial)}/admin/pools/${encodeURIComponent(pool)}/tapes${qs ? `?${qs}` : ''}`;
  const res = await apiRequest<TapeListResponse>(path, {
    namespace,
    logicalLibrary: options?.logicalLibrary,
    signal: options?.signal,
  });
  return res.data;
}

export async function getLibraryTape(
  serial: string,
  namespace: string,
  barcode: string,
  logicalLibrary?: string,
  signal?: AbortSignal,
): Promise<SingleTapeResponse> {
  const path = `/libraries/${encodeURIComponent(serial)}/admin/tapes/${encodeURIComponent(barcode)}`;
  const res = await apiRequest<SingleTapeResponse>(path, {
    namespace,
    logicalLibrary,
    signal,
  });
  return res.data;
}

export async function getPoolTape(
  serial: string,
  namespace: string,
  pool: string,
  barcode: string,
  logicalLibrary?: string,
  signal?: AbortSignal,
): Promise<SingleTapeResponse> {
  const path = `/libraries/${encodeURIComponent(serial)}/admin/pools/${encodeURIComponent(pool)}/tapes/${encodeURIComponent(barcode)}`;
  const res = await apiRequest<SingleTapeResponse>(path, {
    namespace,
    logicalLibrary,
    signal,
  });
  return res.data;
}

export async function getTapePolicy(
  serial: string,
  barcode: string,
  signal?: AbortSignal,
): Promise<TapePolicyResponse> {
  const target = encodeBase64UrlNoPad(barcode);
  const path = `/libraries/${encodeURIComponent(serial)}/admin/policy?kind=tape&target=${encodeURIComponent(target)}`;
  const res = await apiRequest<TapePolicyResponse>(path, {
    signal,
    silent: true,
  });
  return res.data;
}

export async function listFilterPools(
  serial: string,
  namespace: string,
  logicalLibrary?: string,
  signal?: AbortSignal,
): Promise<FilterPoolsResponse> {
  const result = await listPoolScopes(serial, namespace, [logicalLibrary], signal);
  if (result.truncated) throw Error('存储池未读取完整');
  return { library_serial: serial, namespace, logical_library: logicalLibrary, items: result.items, next: null };
}

export async function listFilterLogicalLibraries(
  serial: string,
  namespace: string,
  signal?: AbortSignal,
): Promise<FilterLogicalLibrariesResponse> {
  const res = await apiRequest<FilterLogicalLibrariesResponse>(
    `/libraries/${encodeURIComponent(serial)}/admin/logical-libraries`,
    {
      namespace,
      signal,
      silent: true,
    },
  );
  return res.data;
}

// ---------------------------------------------------------------------------
// Strict Route Hierarchy & Canonical ManagementRequest Mutation Builders
// ---------------------------------------------------------------------------

export interface BaseTapeMutationParams {
  serial: string;
  namespace: string;
  epoch: number;
  barcode: string;
  operation?: string;
  logicalLibrary?: string;
}

export interface MoveTapeParams extends BaseTapeMutationParams {
  source?: number | null;
  destination: TapeDestination;
  pool: string | null;
  volume?: string | null;
  revision?: number | null;
}

export interface AssignTapeParams extends BaseTapeMutationParams {
  /** Target pool UUID to assign the tape into. */
  targetPool: string;
  /** Existing pool UUID if the tape is already pooled (selects pooled vs unassigned route). */
  currentPool?: string | null;
  volume?: string;
  forceFormat?: boolean;
}

export interface PooledTapeSimpleActionParams extends BaseTapeMutationParams {
  pool: string;
  volume: string;
  revision: number;
}

export interface OfflineTapeParams extends PooledTapeSimpleActionParams {
  offlineMessage?: string;
}

export interface TapeSetPatch {
  /** Only false is accepted by ltfsd; bringing a tape online MUST use media-online. */
  online?: false;
  blacklisted?: boolean;
  offline_message?: string;
}

export interface SetTapeParams extends PooledTapeSimpleActionParams {
  patch: TapeSetPatch;
}

export interface ImportTapeParams extends BaseTapeMutationParams {
  pool: string;
  volume?: string | null;
  path: string;
  mergeTapes: boolean;
}

export interface ReclaimTapeParams extends PooledTapeSimpleActionParams {
  unassign: boolean;
}

function withOptionalLogicalLibrary<T extends Record<string, unknown>>(
  change: T,
  logicalLibrary?: string,
): T & { logical_library?: string } {
  if (logicalLibrary) {
    return { ...change, logical_library: logicalLibrary };
  }
  return change;
}

function buildMutationSpec(
  params: BaseTapeMutationParams,
  kind: string,
  summary: string,
  path: string,
  change: Record<string, unknown>,
): SubmitStatefulActionParams & { body: ManagementRequestEnvelope } {
  const operation = params.operation ?? generateOperationUuid();
  const body = buildManagementRequest({
    library: params.serial,
    namespace: params.namespace,
    epoch: params.epoch,
    operation,
    change: withOptionalLogicalLibrary(change, params.logicalLibrary),
  });
  return {
    operation,
    librarySerial: params.serial,
    namespace: params.namespace,
    epoch: params.epoch,
    kind,
    summary,
    method: 'POST',
    path,
    body,
    logicalLibrary: params.logicalLibrary,
  };
}

export function buildMoveTapeMutation(
  params: MoveTapeParams,
): SubmitStatefulActionParams & { body: ManagementRequestEnvelope } {
  const isPooled = Boolean(params.pool);
  const path = isPooled
    ? `/libraries/${encodeURIComponent(params.serial)}/admin/pools/${encodeURIComponent(params.pool!)}/tapes/${encodeURIComponent(params.barcode)}/move`
    : `/libraries/${encodeURIComponent(params.serial)}/admin/tapes/${encodeURIComponent(params.barcode)}/move`;

  const change: Record<string, unknown> = isPooled
    ? {
        barcode: params.barcode,
        destination: params.destination,
        kind: 'media-move',
        pool: params.pool,
        revision: params.revision ?? null,
        volume: params.volume ?? null,
      }
    : {
        barcode: params.barcode,
        destination: params.destination,
        kind: 'media-move',
        pool: null,
        revision: null,
        volume: null,
      };

  if (mockMode) change.source = params.source ?? null;
  const destLabel = params.destination === 'ieslot' ? '运维槽位' : '存储槽';
  return buildMutationSpec(
    params,
    'media-move',
    `移动磁带 ${params.barcode} 至 ${destLabel}`,
    path,
    change,
  );
}

export function buildAssignTapeMutation(
  params: AssignTapeParams,
): SubmitStatefulActionParams & { body: ManagementRequestEnvelope } {
  const isPooled = Boolean(params.currentPool);
  const path = isPooled
    ? `/libraries/${encodeURIComponent(params.serial)}/admin/pools/${encodeURIComponent(params.currentPool!)}/tapes/${encodeURIComponent(params.barcode)}/assign`
    : `/libraries/${encodeURIComponent(params.serial)}/admin/tapes/${encodeURIComponent(params.barcode)}/assign`;

  const change: Record<string, unknown> = {
    barcode: params.barcode,
    confirm_format: true,
    force_format: Boolean(params.forceFormat),
    kind: 'media-assign',
    pool: params.targetPool,
    volume: params.volume ?? generateOperationUuid(),
  };

  return buildMutationSpec(
    params,
    'media-assign',
    `分配磁带 ${params.barcode} 至存储池`,
    path,
    change,
  );
}

export function buildUnassignTapeMutation(
  params: PooledTapeSimpleActionParams,
): SubmitStatefulActionParams & { body: ManagementRequestEnvelope } {
  const path = `/libraries/${encodeURIComponent(params.serial)}/admin/pools/${encodeURIComponent(params.pool)}/tapes/${encodeURIComponent(params.barcode)}/unassign`;
  const change: Record<string, unknown> = {
    barcode: params.barcode,
    kind: 'media-unassign',
    pool: params.pool,
    revision: params.revision,
    volume: params.volume,
  };
  return buildMutationSpec(
    params,
    'media-unassign',
    `退池磁带 ${params.barcode}`,
    path,
    change,
  );
}

export function buildValidateTapeMutation(
  params: PooledTapeSimpleActionParams,
): SubmitStatefulActionParams & { body: ManagementRequestEnvelope } {
  const path = `/libraries/${encodeURIComponent(params.serial)}/admin/pools/${encodeURIComponent(params.pool)}/tapes/${encodeURIComponent(params.barcode)}/validate`;
  const change: Record<string, unknown> = {
    barcode: params.barcode,
    kind: 'media-validate',
    pool: params.pool,
    revision: params.revision,
    volume: params.volume,
  };
  return buildMutationSpec(
    params,
    'media-validate',
    `校验磁带 ${params.barcode}`,
    path,
    change,
  );
}

export function buildOnlineTapeMutation(
  params: PooledTapeSimpleActionParams,
): SubmitStatefulActionParams & { body: ManagementRequestEnvelope } {
  const path = `/libraries/${encodeURIComponent(params.serial)}/admin/pools/${encodeURIComponent(params.pool)}/tapes/${encodeURIComponent(params.barcode)}/online`;
  const change: Record<string, unknown> = {
    barcode: params.barcode,
    kind: 'media-online',
    pool: params.pool,
    revision: params.revision,
    volume: params.volume,
  };
  return buildMutationSpec(
    params,
    'media-online',
    `上线磁带 ${params.barcode}`,
    path,
    change,
  );
}

export function buildOfflineTapeMutation(
  params: OfflineTapeParams,
): SubmitStatefulActionParams & { body: ManagementRequestEnvelope } {
  const path = `/libraries/${encodeURIComponent(params.serial)}/admin/pools/${encodeURIComponent(params.pool)}/tapes/${encodeURIComponent(params.barcode)}/offline`;
  const patch: Record<string, unknown> = {
    online: false,
  };
  const trimmedMsg = params.offlineMessage?.trim();
  if (trimmedMsg) {
    patch.offline_message = trimmedMsg;
  }
  const change: Record<string, unknown> = {
    barcode: params.barcode,
    kind: 'tape',
    patch,
    pool: params.pool,
    revision: params.revision,
    volume: params.volume,
  };
  return buildMutationSpec(
    params,
    'tape',
    `下线磁带 ${params.barcode}`,
    path,
    change,
  );
}

export function buildSetTapeMutation(
  params: SetTapeParams,
): SubmitStatefulActionParams & { body: ManagementRequestEnvelope } {
  const path = `/libraries/${encodeURIComponent(params.serial)}/admin/pools/${encodeURIComponent(params.pool)}/tapes/${encodeURIComponent(params.barcode)}/set`;
  const patch: Record<string, unknown> = {};
  if (params.patch.online === false) {
    patch.online = false;
  }
  if (typeof params.patch.blacklisted === 'boolean') {
    patch.blacklisted = params.patch.blacklisted;
  }
  const trimmedMsg = params.patch.offline_message?.trim();
  if (trimmedMsg) {
    patch.offline_message = trimmedMsg;
  }

  const change: Record<string, unknown> = {
    barcode: params.barcode,
    kind: 'tape',
    patch,
    pool: params.pool,
    revision: params.revision,
    volume: params.volume,
  };
  return buildMutationSpec(
    params,
    'tape',
    `更新磁带属性 ${params.barcode}`,
    path,
    change,
  );
}

export function buildImportTapeMutation(
  params: ImportTapeParams,
): SubmitStatefulActionParams & { body: ManagementRequestEnvelope } {
  const path = `/libraries/${encodeURIComponent(params.serial)}/admin/pools/${encodeURIComponent(params.pool)}/tapes/${encodeURIComponent(params.barcode)}/import`;
  const change: Record<string, unknown> = {
    barcode: params.barcode,
    kind: 'media-import',
    merge_tapes: Boolean(params.mergeTapes),
    path: params.path.trim() || '/',
    pool: params.pool,
    volume: params.volume ?? null,
  };
  return buildMutationSpec(
    params,
    'media-import',
    `导入磁带 ${params.barcode}`,
    path,
    change,
  );
}

export function buildReclaimTapeMutation(
  params: ReclaimTapeParams,
): SubmitStatefulActionParams & { body: ManagementRequestEnvelope } {
  const path = `/libraries/${encodeURIComponent(params.serial)}/admin/pools/${encodeURIComponent(params.pool)}/tapes/${encodeURIComponent(params.barcode)}/reclaim`;
  const change: Record<string, unknown> = {
    barcode: params.barcode,
    confirm_format: true,
    kind: 'media-reclaim',
    pool: params.pool,
    revision: params.revision,
    unassign: Boolean(params.unassign),
    volume: params.volume,
  };
  return buildMutationSpec(
    params,
    'media-reclaim',
    `回收磁带 ${params.barcode}`,
    path,
    change,
  );
}
