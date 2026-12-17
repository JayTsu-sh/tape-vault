import { apiRequest } from './http';
import type { ApiResponse } from './http';
import { buildManagementRequest } from './tasksApi';
import type { ManagementRequestEnvelope, ManagementTask } from './tasksApi';
import type {
  InventoryState,
  LibrarySummary,
  RobotMediaItem,
  SharedIeSlotItem,
  SlotItemStatus,
  StorageSlotItem,
} from './types';

export type LibraryHandoffPhase =
  | 'releasing'
  | 'released'
  | 'loading'
  | 'blocked'
  | 'online'
  | 'failed';

export interface LibraryHandoff {
  library_serial: string;
  namespace: string;
  operation: string;
  release: string | null;
  phase: LibraryHandoffPhase;
  release_key?: number | null;
  release_retry_used?: boolean;
  attempt_key?: number | null;
  owner_epoch?: number | null;
  devices?: string[];
  detail?: string | null;
}

export type LibraryHandoffRequest =
  | { action: 'release' }
  | { action: 'acquire'; release: string };

export interface LibrarySlotLayout {
  layout_complete?: boolean;
  storage_slots?: StorageSlotItem[] | null;
  slots?: StorageSlotItem[] | null;
  shared_ie_slots?: SharedIeSlotItem[] | null;
  ie_slots?: SharedIeSlotItem[] | null;
  robot_media?: RobotMediaItem[] | null;
  [key: string]: unknown;
}

export interface LibraryInventoryDetail {
  owner?: number | null;
  round?: number | null;
  observed_at?: string | null;
  drives?: Array<Record<string, unknown>>;
  volumes?: Array<Record<string, unknown>>;
  slot_layout?: LibrarySlotLayout | null;
  robot_media?: RobotMediaItem[] | null;
  [key: string]: unknown;
}

export interface LibraryDetailView extends Omit<LibrarySummary, 'inventory'> {
  inventory?: LibraryInventoryDetail | null;
  handoff?: LibraryHandoff | null;
  [key: string]: unknown;
}

export interface LibraryDetailResponse {
  version: number;
  library_serial: string;
  namespace: string;
  library: LibraryDetailView;
}

export interface LibraryRescanChange extends Record<string, unknown> {
  kind: 'library-rescan';
}

export function isHandoffInProgress(phase: LibraryHandoffPhase): boolean {
  return phase === 'releasing' || phase === 'loading';
}

export function getLibraryDisplayName(
  lib: Pick<LibrarySummary, 'library_serial' | 'name'>,
): string {
  const alias = lib.name?.trim();
  if (alias && alias !== lib.library_serial) {
    return alias;
  }
  return lib.library_serial;
}

export interface InventoryLikeLibrary {
  inventory_state?: InventoryState;
  inventory_collected_at?: string | null;
  inventory?: { observed_at?: string | null } | null;
  inventory_owner_current?: boolean;
  inventory_observation?: { owner_matches_current?: boolean; observed_at?: string | null } | null;
  num_of_volumes?: number | null;
  num_of_slots?: number | null;
  num_of_drives?: number | null;
}

export function resolveInventoryCollectedAt(lib: InventoryLikeLibrary): string | null {
  return (
    lib.inventory_collected_at ??
    lib.inventory?.observed_at ??
    lib.inventory_observation?.observed_at ??
    null
  );
}

export function resolveInventoryState(lib: InventoryLikeLibrary): InventoryState {
  if (lib.inventory === null || lib.inventory_state === 'uncollected') return 'uncollected';
  if (lib.inventory_owner_current === false || lib.inventory_observation?.owner_matches_current === false ||
      lib.inventory_state === 'stale') return 'stale';
  if (lib.inventory_state === 'current' || resolveInventoryCollectedAt(lib)) return 'current';
  return lib.inventory || [lib.num_of_drives, lib.num_of_slots, lib.num_of_volumes].some((n) => n != null)
    ? 'current' : 'uncollected';
}

function normalizeSlotStatus(rawStatus: unknown, barcode: string | null, reserved?: boolean): SlotItemStatus {
  if (rawStatus === 'empty' && (barcode || reserved)) return 'unknown';
  if (
    rawStatus === 'empty' ||
    rawStatus === 'data' ||
    rawStatus === 'cleaning' ||
    rawStatus === 'reserved' ||
    rawStatus === 'unknown'
  ) {
    return rawStatus;
  }
  if (reserved) {
    return 'reserved';
  }
  if (barcode) {
    return 'data';
  }
  return 'unknown';
}

export function extractStorageSlots(
  lib: Partial<LibraryDetailView> | Partial<LibrarySummary> | null | undefined,
): StorageSlotItem[] | null {
  if (!lib) {
    return null;
  }
  const slotLayout = (lib.inventory as LibraryInventoryDetail | null | undefined)?.slot_layout;
  const raw =
    (Array.isArray(lib.storage_slots) ? lib.storage_slots : null) ??
    (Array.isArray(slotLayout?.storage_slots) ? slotLayout.storage_slots : null) ??
    (Array.isArray(slotLayout?.slots) ? slotLayout.slots : null);

  if (!raw ||
      new Set(raw.map((slot) => slot?.address)).size !== raw.length ||
      raw.some((slot) => !Number.isInteger(slot?.address) || slot.address < 0 || slot.address > 65535)) {
    return null;
  }

  return raw.map((entry, idx) => {
    const obj = (entry && typeof entry === 'object' ? entry : {}) as Record<string, unknown>;
    const address = typeof obj.address === 'number' ? obj.address : idx + 1;
    const displayIndex =
      typeof obj.display_index === 'number' ? obj.display_index : idx + 1;
    const barcode = typeof obj.barcode === 'string' && obj.barcode.trim() ? obj.barcode.trim() : null;
    const reserved = obj.reserved === true;
    const status = (lib.layout_complete === false || slotLayout?.layout_complete === false) && !barcode && !reserved && obj.status !== 'reserved'
      ? 'unknown' : normalizeSlotStatus(obj.status, barcode, reserved);
    return {
      address,
      display_index: displayIndex,
      status,
      barcode,
      reserved: reserved || status === 'reserved',
      logical_library_id:
        typeof obj.logical_library_id === 'string' ? obj.logical_library_id : null,
      logical_library_name:
        typeof obj.logical_library_name === 'string' ? obj.logical_library_name : null,
    };
  });
}

// ltfsd publishes the address map only with complete slot coverage and a barcode
// for every loaded element. Never infer empty slots from the count alone.
function mappedIeSlots(lib: Partial<LibraryDetailView>): SharedIeSlotItem[] | null {
  const inv = lib.inventory;
  const start = inv?.slot_layout?.ie_start;
  const count = inv?.num_of_ieslots ?? lib.num_of_ieslots;
  if (lib.layout_complete === false || inv?.slot_layout?.layout_complete === false ||
      typeof start !== 'number' || !Number.isInteger(start) || start < 0 ||
      typeof count !== 'number' || !Number.isInteger(count) || count < 0 ||
      start + count > 65536 || (lib.num_of_ieslots != null && count !== lib.num_of_ieslots) ||
      !Array.isArray(inv?.volumes)) return null;

  const slots = Array.from({ length: count }, (_, i): SharedIeSlotItem => ({
    address: start + i, display_index: i + 1, status: 'empty', barcode: null,
  }));
  const seen = new Set<string>();
  for (const volume of inv.volumes) {
    if (!volume || typeof volume.address !== 'number' || !Number.isInteger(volume.address)) return null;
    const slot = slots[volume.address - start];
    if (volume.element_type !== 3) {
      if (slot) return null;
      continue;
    }
    const barcode = typeof volume.barcode === 'string' ? volume.barcode.trim() : '';
    if (!slot || slot.barcode || !barcode || seen.has(barcode)) return null;
    seen.add(barcode);
    slot.barcode = barcode;
    slot.status = volume.medium_type === 2 ? 'cleaning' : 'data';
  }
  return slots;
}

export function extractSharedIeSlots(
  lib: Partial<LibraryDetailView> | Partial<LibrarySummary> | null | undefined,
): SharedIeSlotItem[] | null {
  if (!lib) {
    return null;
  }
  if (lib.inventory_state === 'uncollected') {
    return null;
  }
  const slotLayout = (lib.inventory as LibraryInventoryDetail | null | undefined)?.slot_layout;
  const raw =
    (Array.isArray(lib.shared_ie_slots) ? lib.shared_ie_slots : null) ??
    (Array.isArray(slotLayout?.shared_ie_slots) ? slotLayout.shared_ie_slots : null) ??
    (Array.isArray(slotLayout?.ie_slots) ? slotLayout.ie_slots : null);

  if (lib.layout_complete === false || slotLayout?.layout_complete === false) return null;
  if (!raw) {
    return mappedIeSlots(lib as Partial<LibraryDetailView>);
  }
  if (lib.num_of_ieslots != null && raw.length !== lib.num_of_ieslots) return null;
  const addresses = new Set(raw.map(slot => slot?.address));
  if (addresses.size !== raw.length || raw.some(slot =>
    !Number.isInteger(slot?.address) || slot.address < 0 || slot.address > 65535
  )) return null;

  return raw.map((entry, idx) => {
    const obj = (entry && typeof entry === 'object' ? entry : {}) as Record<string, unknown>;
    const address = typeof obj.address === 'number' ? obj.address : idx + 1;
    const displayIndex =
      typeof obj.display_index === 'number' ? obj.display_index : idx + 1;
    const barcode = typeof obj.barcode === 'string' && obj.barcode.trim() ? obj.barcode.trim() : null;
    const status = normalizeSlotStatus(obj.status, barcode);
    return {
      address,
      display_index: displayIndex,
      status,
      barcode,
      pool_id: typeof obj.pool_id === 'string' ? obj.pool_id : null,
      pool_name: typeof obj.pool_name === 'string' ? obj.pool_name : null,
      logical_library_id:
        typeof obj.logical_library_id === 'string' ? obj.logical_library_id : null,
      logical_library_name:
        typeof obj.logical_library_name === 'string' ? obj.logical_library_name : null,
    };
  });
}

export function extractRobotMedia(
  lib: Partial<LibraryDetailView> | Partial<LibrarySummary> | null | undefined,
): RobotMediaItem[] {
  if (!lib) {
    return [];
  }
  const inv = lib.inventory as LibraryInventoryDetail | null | undefined;
  const raw =
    (Array.isArray(lib.robot_media) ? lib.robot_media : null) ??
    (Array.isArray(inv?.robot_media) ? inv.robot_media : null) ??
    (Array.isArray(inv?.slot_layout?.robot_media) ? inv.slot_layout.robot_media : null);

  if (!raw) {
    return [];
  }

  return raw
    .filter((entry) => entry && typeof entry === 'object')
    .map((entry) => {
      const obj = entry as Record<string, unknown>;
      const barcode = typeof obj.barcode === 'string' && obj.barcode.trim() ? obj.barcode.trim() : null;
      return {
        address: typeof obj.address === 'number' ? obj.address : undefined,
        barcode,
        status: normalizeSlotStatus(obj.status, barcode),
      };
    });
}

export function isSlotLayoutComplete(
  lib: Partial<LibraryDetailView> | Partial<LibrarySummary> | null | undefined,
  storageSlots: StorageSlotItem[] | null,
): boolean {
  if (!lib) {
    return false;
  }
  const slotLayout = (lib.inventory as LibraryInventoryDetail | null | undefined)?.slot_layout;
  if (lib.layout_complete === false || slotLayout?.layout_complete === false) {
    return false;
  }
  if (lib.layout_complete === true || slotLayout?.layout_complete === true) {
    return true;
  }
  const expectedTotal = typeof lib.num_of_slots === 'number' ? lib.num_of_slots : null;
  if (expectedTotal !== null && expectedTotal > 0) {
    if (!storageSlots || storageSlots.length < expectedTotal) {
      return false;
    }
    return true;
  }
  if (storageSlots !== null) {
    return true;
  }
  return expectedTotal === 0;
}

export interface SharedIeSummary {
  collected: boolean;
  occupied: number | null;
  total: number | null;
}

/**
 * Computes deduplicated Shared I/E slot occupancy across physical libraries.
 * Each physical library is counted at most once regardless of logical library count (AC13).
 */
export function computeSharedIeSummary(
  libraries: Array<Partial<LibraryDetailView> | Partial<LibrarySummary>>,
): SharedIeSummary {
  const seen = new Set<string>();
  let anyCollected = false;
  let total = 0;
  let occupied = 0;
  let occupiedKnown = true;

  for (const lib of libraries) {
    const key = lib.library_serial ?? '';
    if (key) {
      if (seen.has(key)) {
        continue;
      }
      seen.add(key);
    }

    const invState = resolveInventoryState(lib as LibrarySummary);
    if (invState === 'uncollected') {
      continue;
    }

    const ieSlots = extractSharedIeSlots(lib);
    if (ieSlots !== null) {
      anyCollected = true;
      total += ieSlots.length;
      if (ieSlots.some(slot => slot.status === 'unknown')) occupiedKnown = false;
      occupied += ieSlots.filter(
        (slot) =>
          slot.status === 'data' || slot.status === 'cleaning' || slot.status === 'reserved',
      ).length;
    } else if (typeof lib.num_of_ieslots === 'number') {
      anyCollected = true;
      total += lib.num_of_ieslots;
      if (lib.num_of_ieslots > 0) {
        occupiedKnown = false;
      }
    }
  }

  if (!anyCollected) {
    return { collected: false, occupied: null, total: null };
  }

  return {
    collected: true,
    occupied: occupiedKnown ? occupied : null,
    total,
  };
}

export function rescanLibraryPath(serial: string): string {
  return `/libraries/${encodeURIComponent(serial)}/admin/library/rescan`;
}

export function handoffPath(serial: string, operation: string): string {
  return `/libraries/${encodeURIComponent(serial)}/admin/library/handoffs/${encodeURIComponent(operation)}`;
}

export function buildRescanRequest(
  serial: string,
  namespace: string,
  epoch: number,
  operation?: string,
): ManagementRequestEnvelope<LibraryRescanChange> {
  return buildManagementRequest<LibraryRescanChange>({
    library: serial,
    namespace,
    epoch,
    operation,
    change: { kind: 'library-rescan' },
  });
}

export async function getLibraryDetail(
  serial: string,
  namespace: string,
  signal?: AbortSignal,
): Promise<LibraryDetailResponse> {
  const res = await apiRequest<LibraryDetailResponse>(
    `/libraries/${encodeURIComponent(serial)}/admin/library`,
    {
      method: 'GET',
      namespace,
      signal,
    },
  );
  return res.data;
}

export async function rescanLibrary(
  serial: string,
  namespace: string,
  epoch: number,
  operation?: string,
): Promise<ApiResponse<ManagementTask>> {
  const request = buildRescanRequest(serial, namespace, epoch, operation);
  return apiRequest<ManagementTask>(rescanLibraryPath(serial), {
    method: 'POST',
    namespace,
    body: request,
  });
}

export async function submitLibraryHandoff(
  serial: string,
  namespace: string,
  operation: string,
  payload: LibraryHandoffRequest,
): Promise<ApiResponse<LibraryHandoff>> {
  return apiRequest<LibraryHandoff>(handoffPath(serial, operation), {
    method: 'PUT',
    namespace,
    body: payload,
  });
}

export async function getLibraryHandoff(
  serial: string,
  namespace: string,
  operation: string,
  options?: { signal?: AbortSignal; silent?: boolean },
): Promise<LibraryHandoff> {
  const res = await apiRequest<LibraryHandoff>(handoffPath(serial, operation), {
    method: 'GET',
    namespace,
    signal: options?.signal,
    silent: options?.silent,
  });
  return res.data;
}
