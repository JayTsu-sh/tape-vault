import { apiRequest } from './http';
import { buildManagementRequest } from './tasksApi';
import type { ManagementRequestEnvelope } from './tasksApi';
import type {
  DriveMountState,
  DriveServiceState,
  InventoryObservation,
} from './types';

export const DRIVE_ROLE_FLAGS = ['m', 'r', 'g'] as const;
export type DriveRoleFlag = (typeof DRIVE_ROLE_FLAGS)[number];

export interface DrivePolicy {
  revision: number;
  enabled: boolean;
  role: string;
}

export const DEFAULT_DRIVE_POLICY: DrivePolicy = {
  revision: 0,
  enabled: true,
  role: 'mrg',
};

export interface DrivePolicyResponse {
  library_serial: string;
  namespace: string;
  kind: 'drive';
  target: string;
  policy: DrivePolicy;
}

export interface DriveRecallInfo {
  operation: string;
  state: string;
  volume: string;
}

export interface DriveItem {
  serial: string;
  library_serial?: string;
  state?: string;
  mount_state?: DriveMountState;
  service_state?: DriveServiceState;
  handoff_phase?: string | null;
  observed_at?: string | null;
  logical_library_id?: string | null;
  logical_library_name?: string | null;
  owner?: number | null;
  owner_epoch?: number | null;
  volume?: string | null;
  barcode?: string | null;
  loaded_barcode?: string | null;
  tape?: string | null;
  media?: string | null;
  operation?: string | null;
  recall?: DriveRecallInfo | null;
  policy?: DrivePolicy | null;
  address?: number | null;
  [key: string]: unknown;
}

export interface DriveListResponse {
  version?: number;
  library_serial: string;
  namespace: string;
  inventory_observation?: InventoryObservation | null;
  active_node?: number | null;
  items: DriveItem[];
}

export interface DriveDetailResponse {
  version?: number;
  library_serial: string;
  namespace: string;
  inventory_observation?: InventoryObservation | null;
  active_node?: number | null;
  item: DriveItem;
}

export interface ClusterNodeRecord {
  id: number;
  endpoint?: string;
  reported_eligible?: boolean;
  reported_drives?: number;
  active?: boolean;
  [key: string]: unknown;
}

export interface NodeListResponse {
  version?: number;
  library_serial: string;
  namespace: string;
  inventory_observation?: InventoryObservation | null;
  active_node?: number | null;
  items: ClusterNodeRecord[];
}

export interface NodeDetailResponse {
  version?: number;
  library_serial: string;
  namespace: string;
  inventory_observation?: InventoryObservation | null;
  active_node?: number | null;
  item: ClusterNodeRecord;
}

export interface LogicalLibraryOption {
  id: string;
  name: string;
  revision: number;
  drives: string[];
}

interface RawLogicalLibrariesResponse {
  items?: Array<{
    id: string;
    name: string;
    revision?: number;
    resources?: {
      drives?: string[];
    };
  }>;
}

export interface DrivePolicyPatch {
  enabled: boolean;
  role: string;
}

export interface DrivePolicyChange {
  kind: 'drive';
  serial: string;
  revision: number;
  patch: DrivePolicyPatch;
  [key: string]: unknown;
}

export interface BuildDrivePolicyRequestParams {
  library: string;
  namespace: string;
  epoch: number;
  operation?: string;
  serial: string;
  revision: number;
  enabled: boolean;
  role: string | readonly DriveRoleFlag[];
}

const BASE64URL_ALPHABET = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_';

function utf8Bytes(input: string): Uint8Array {
  if (typeof TextEncoder !== 'undefined') {
    return new TextEncoder().encode(input);
  }
  const encoded = unescape(encodeURIComponent(input));
  const bytes = new Uint8Array(encoded.length);
  for (let i = 0; i < encoded.length; i += 1) {
    bytes[i] = encoded.charCodeAt(i);
  }
  return bytes;
}

/**
 * Encodes a UTF-8 string as URL-safe Base64 without padding (RFC 4648 §5, URL_SAFE_NO_PAD).
 */
export function encodeBase64UrlNoPad(input: string): string {
  const bytes = utf8Bytes(input);
  let output = '';
  for (let i = 0; i < bytes.length; i += 3) {
    const b0 = bytes[i];
    const has1 = i + 1 < bytes.length;
    const has2 = i + 2 < bytes.length;
    const b1 = has1 ? bytes[i + 1] : 0;
    const b2 = has2 ? bytes[i + 2] : 0;

    const triple = (b0 << 16) | (b1 << 8) | b2;
    output += BASE64URL_ALPHABET[(triple >> 18) & 0x3f];
    output += BASE64URL_ALPHABET[(triple >> 12) & 0x3f];
    if (has1) {
      output += BASE64URL_ALPHABET[(triple >> 6) & 0x3f];
    }
    if (has2) {
      output += BASE64URL_ALPHABET[triple & 0x3f];
    }
  }
  return output;
}

export function parseDriveRole(role: string | undefined | null): DriveRoleFlag[] {
  if (!role) {
    return [];
  }
  const lower = role.toLowerCase();
  const seen = new Set<DriveRoleFlag>();
  for (const ch of lower) {
    if (ch === 'm' || ch === 'r' || ch === 'g') {
      seen.add(ch);
    }
  }
  return DRIVE_ROLE_FLAGS.filter((flag) => seen.has(flag));
}

export function normalizeDriveRole(input: string | readonly string[]): string {
  const flags = typeof input === 'string' ? parseDriveRole(input) : parseDriveRole(input.join(''));
  return flags.join('');
}

export async function listDrives(
  serial: string,
  namespace: string,
  logicalLibrary?: string,
  signal?: AbortSignal,
): Promise<DriveListResponse> {
  const res = await apiRequest<DriveListResponse>(
    `/libraries/${encodeURIComponent(serial)}/admin/drives`,
    {
      namespace,
      logicalLibrary,
      signal,
    },
  );
  return res.data;
}

export async function getDrive(
  serial: string,
  namespace: string,
  target: string,
  logicalLibrary?: string,
  signal?: AbortSignal,
): Promise<DriveDetailResponse> {
  const res = await apiRequest<DriveDetailResponse>(
    `/libraries/${encodeURIComponent(serial)}/admin/drives/${encodeURIComponent(target)}`,
    {
      namespace,
      logicalLibrary,
      signal,
    },
  );
  return res.data;
}

export async function getDrivePolicy(
  serial: string,
  driveSerial: string,
  options?: { signal?: AbortSignal; silent?: boolean },
): Promise<DrivePolicyResponse> {
  const encodedTarget = encodeBase64UrlNoPad(driveSerial);
  const res = await apiRequest<Partial<DrivePolicyResponse>>(
    `/libraries/${encodeURIComponent(serial)}/admin/policy?kind=drive&target=${encodedTarget}`,
    {
      signal: options?.signal,
      silent: options?.silent,
    },
  );
  const data = res.data ?? {};
  const policy: DrivePolicy = data.policy
    ? {
        revision:
          typeof data.policy.revision === 'number'
            ? data.policy.revision
            : DEFAULT_DRIVE_POLICY.revision,
        enabled:
          typeof data.policy.enabled === 'boolean'
            ? data.policy.enabled
            : DEFAULT_DRIVE_POLICY.enabled,
        role:
          typeof data.policy.role === 'string' && data.policy.role.length > 0
            ? data.policy.role
            : DEFAULT_DRIVE_POLICY.role,
      }
    : { ...DEFAULT_DRIVE_POLICY };

  return {
    library_serial: data.library_serial ?? serial,
    namespace: data.namespace ?? '',
    kind: 'drive',
    target: data.target ?? driveSerial,
    policy,
  };
}

export async function listNodes(
  serial: string,
  namespace: string,
  signal?: AbortSignal,
): Promise<NodeListResponse> {
  const res = await apiRequest<NodeListResponse>(
    `/libraries/${encodeURIComponent(serial)}/admin/nodes`,
    {
      namespace,
      signal,
    },
  );
  return res.data;
}

export async function getNode(
  serial: string,
  namespace: string,
  target: string | number,
  signal?: AbortSignal,
): Promise<NodeDetailResponse> {
  const res = await apiRequest<NodeDetailResponse>(
    `/libraries/${encodeURIComponent(serial)}/admin/nodes/${encodeURIComponent(String(target))}`,
    {
      namespace,
      signal,
    },
  );
  return res.data;
}

export async function listLogicalLibraryOptions(
  serial: string,
  namespace: string,
  signal?: AbortSignal,
): Promise<LogicalLibraryOption[]> {
  const res = await apiRequest<RawLogicalLibrariesResponse>(
    `/libraries/${encodeURIComponent(serial)}/admin/logical-libraries`,
    {
      namespace,
      signal,
      silent: true,
    },
  );
  const items = res.data?.items ?? [];
  return items.map((item) => ({
    id: item.id,
    name: item.name,
    revision: typeof item.revision === 'number' ? item.revision : 1,
    drives: Array.isArray(item.resources?.drives) ? item.resources.drives : [],
  }));
}

export function buildDrivePolicyRequest(
  params: BuildDrivePolicyRequestParams,
): ManagementRequestEnvelope<DrivePolicyChange> {
  const normalizedRole = normalizeDriveRole(params.role);
  if (!normalizedRole) {
    throw new Error('驱动器角色不能为空，须至少包含 m、r、g 中的一项');
  }
  if (!Number.isInteger(params.revision) || params.revision < 0) {
    throw new Error('驱动器策略修订版本须为非负整数');
  }
  return buildManagementRequest<DrivePolicyChange>({
    library: params.library,
    namespace: params.namespace,
    epoch: params.epoch,
    operation: params.operation,
    change: {
      kind: 'drive',
      serial: params.serial,
      revision: params.revision,
      patch: {
        enabled: params.enabled,
        role: normalizedRole,
      },
    },
  });
}

export interface DriveRelatedOperation {
  operation: string;
  kind?: string;
  state?: string;
  volume?: string;
}

/**
 * User-facing Phase 1 read-only drive model (P04 / AC01 / AC06).
 * Intentionally omits internal topology fields (node, owner, owner_epoch, FDB).
 */
export interface NormalizedDriveRecord {
  serial: string;
  library_serial: string;
  logical_library_id: string | null;
  logical_library_name: string | null;
  address: number | null;
  mount_state: DriveMountState;
  barcode: string | null;
  service_state: DriveServiceState;
  handoff_phase: string | null;
  observed_at: string | null;
  related_operations: DriveRelatedOperation[];
}

const VALID_SERVICE_STATES = new Set<DriveServiceState>([
  'idle',
  'ready',
  'recovering',
  'unavailable',
]);

const HANDOFF_PHASE_STATES = new Set<string>(['releasing', 'released', 'loading', 'blocked']);

export function extractDriveBarcode(raw: DriveItem): string | null {
  const candidates = [raw.barcode, raw.loaded_barcode, raw.tape, raw.media];
  for (const candidate of candidates) {
    if (typeof candidate === 'string' && candidate.trim().length > 0) {
      return candidate.trim();
    }
  }
  return null;
}

export function resolveDriveMountState(raw: DriveItem): DriveMountState {
  if (raw.mount_state === 'loaded' || raw.mount_state === 'empty' || raw.mount_state === 'unknown') {
    return raw.mount_state;
  }
  const barcode = extractDriveBarcode(raw);
  if (barcode || (typeof raw.volume === 'string' && raw.volume.trim().length > 0)) {
    return 'loaded';
  }
  if (raw.empty === true) {
    return 'empty';
  }
  // Inventory-only response with known address and explicit null barcode/empty media
  if (
    typeof raw.address === 'number' &&
    ('barcode' in raw || 'loaded_barcode' in raw || 'tape' in raw || 'media' in raw)
  ) {
    return 'empty';
  }
  return 'unknown';
}

export function resolveDriveHandoffPhase(raw: DriveItem): string | null {
  if (typeof raw.handoff_phase === 'string' && raw.handoff_phase.trim().length > 0) {
    const normalized = raw.handoff_phase.trim().toLowerCase();
    if (normalized !== 'online' && normalized !== 'none') {
      return normalized;
    }
  }
  if (typeof raw.state === 'string') {
    const normalized = raw.state.trim().toLowerCase();
    if (HANDOFF_PHASE_STATES.has(normalized)) {
      return normalized;
    }
  }
  return null;
}

export function resolveDriveServiceState(raw: DriveItem): DriveServiceState {
  if (typeof raw.service_state === 'string') {
    const normalized = raw.service_state.trim().toLowerCase() as DriveServiceState;
    if (VALID_SERVICE_STATES.has(normalized)) {
      return normalized;
    }
    if (normalized === 'unknown') {
      return 'unknown';
    }
  }
  if (typeof raw.state === 'string') {
    const normalized = raw.state.trim().toLowerCase() as DriveServiceState;
    if (VALID_SERVICE_STATES.has(normalized)) {
      return normalized;
    }
  }
  return 'unknown';
}

export function normalizeDriveItem(
  raw: DriveItem,
  librarySerial: string,
  fallbackObservedAt?: string | null,
  logicalLibraryByDrive?: Map<string, { id: string; name: string }>,
): NormalizedDriveRecord {
  const barcode = extractDriveBarcode(raw);
  const mappedLl = logicalLibraryByDrive?.get(raw.serial);
  const relatedOperations: DriveRelatedOperation[] = [];

  if (raw.recall && typeof raw.recall.operation === 'string' && raw.recall.operation.trim()) {
    relatedOperations.push({
      operation: raw.recall.operation.trim(),
      kind: '召回',
      state: raw.recall.state,
      volume: raw.recall.volume,
    });
  } else if (typeof raw.operation === 'string' && raw.operation.trim()) {
    relatedOperations.push({
      operation: raw.operation.trim(),
    });
  }

  return {
    serial: raw.serial,
    library_serial: raw.library_serial || librarySerial,
    logical_library_id: raw.logical_library_id ?? mappedLl?.id ?? null,
    logical_library_name: raw.logical_library_name ?? mappedLl?.name ?? null,
    address: typeof raw.address === 'number' ? raw.address : null,
    mount_state: resolveDriveMountState(raw),
    barcode,
    service_state: resolveDriveServiceState(raw),
    handoff_phase: resolveDriveHandoffPhase(raw),
    observed_at:
      (typeof raw.observed_at === 'string' && raw.observed_at) || fallbackObservedAt || null,
    related_operations: relatedOperations,
  };
}

