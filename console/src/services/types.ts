export interface ClusterExecutorInfo {
  node: number;
  round: number;
  fenced?: boolean;
}

export interface ClusterVip {
  address: string;
  token: number;
  holder?: {
    node: number;
    round: number;
  } | null;
}

export interface ClusterNodeInfo {
  id: number;
  endpoint?: string;
  advertised_eligible?: boolean;
  reported_eligible?: boolean;
  drives?: number;
  reported_drives?: number;
  active?: boolean;
}

export interface InventoryObservation {
  observed_at?: string | null;
  owner?: number | null;
  round?: number | null;
  owner_matches_current?: boolean;
  owner_current?: boolean;
}

export interface ClusterLibraryEntry {
  name?: string;
  id?: string;
  serial?: string;
  changer_serial?: string;
  model?: string;
  scsi_vendor_id?: string;
  scsi_product_id?: string;
  scsi_firmware_revision?: string;
  num_of_drives?: number;
  drive_serials?: string[];
  num_of_ieslots?: number;
  num_of_slots?: number;
  host_device_name?: string;
  host_scsi_address?: string;
  host_device_node?: number;
  active_node?: number | null;
  nodes?: ClusterNodeInfo[];
  executor?: ClusterExecutorInfo | null;
  executor_ready?: boolean;
  inventory_observation?: InventoryObservation | null;
  applied_index?: number;
}

export interface ClusterStatus {
  id: number;
  role: string;
  leader: number | null;
  term: number;
  applied_index: number;
  default_library?: string | null;
  gateway?: {
    executor: ClusterExecutorInfo | null;
    executor_ready: boolean;
  } | null;
  vips?: ClusterVip[];
  libraries?: ClusterLibraryEntry[];
}

export interface ReadyzResponse {
  ready?: boolean;
  mode?: string;
  business_ready?: boolean;
  error?: string;
}

export type InventoryState = 'current' | 'stale' | 'uncollected';

export type SlotItemStatus = 'empty' | 'data' | 'cleaning' | 'reserved' | 'unknown';

export interface StorageSlotItem {
  address: number;
  display_index?: number;
  status: SlotItemStatus;
  barcode?: string | null;
  logical_library_id?: string | null;
  logical_library_name?: string | null;
  reserved?: boolean;
}

export interface SharedIeSlotItem {
  address: number;
  display_index?: number;
  status: SlotItemStatus;
  barcode?: string | null;
  pool_id?: string | null;
  pool_name?: string | null;
  logical_library_id?: string | null;
  logical_library_name?: string | null;
}

export interface RobotMediaItem {
  address?: number;
  barcode?: string | null;
  status?: SlotItemStatus;
}

export type DriveMountState = 'loaded' | 'empty' | 'unknown';

export type DriveServiceState =
  | 'idle'
  | 'ready'
  | 'recovering'
  | 'unavailable'
  | 'unknown';

export interface DriveDomainInfo {
  serial: string;
  library_serial?: string;
  address?: number | null;
  mount_state?: DriveMountState;
  service_state?: DriveServiceState;
  handoff_phase?: string | null;
  barcode?: string | null;
  observed_at?: string | null;
  logical_library_id?: string | null;
  logical_library_name?: string | null;
}

export type TapePurpose = 'data' | 'cleaning';

export type TapePresence = 'observed' | 'not_observed' | 'unknown';

export type TapeLocationKind = 'slot' | 'drive' | 'shared_ie' | 'robot' | 'unknown';

export interface TapeLocationInfo {
  kind: TapeLocationKind;
  slot_number?: number | null;
  address?: number | null;
  drive_serial?: string | null;
  label?: string | null;
}

export interface TapeDomainInfo {
  barcode: string;
  library_serial?: string;
  purpose?: TapePurpose;
  presence?: TapePresence;
  location?: TapeLocationInfo | Record<string, unknown> | null;
  capacity_source?: string | null;
  reclaimable_bytes?: number | null;
  media_type?: string | null;
  disabled_reason?: string | null;
  logical_library_id?: string | null;
  logical_library_name?: string | null;
}

export interface ReplicatedPoolMember {
  pool_id: string;
  pool_name?: string;
  library_serial: string;
  status?: string;
  detail?: string | null;
}

export interface ReplicatedPoolRecord {
  id: string;
  name: string;
  members: ReplicatedPoolMember[];
  status: string;
  conflict_summary?: string | null;
  created_at?: string | null;
}

export interface ConsoleScopeFilter {
  librarySerial: string;
  logicalLibraryId?: string;
  poolId?: string;
}

export interface LibrarySummary {
  membership_revision?: string;
  registration_pending?: boolean;
  device?: { scsi_vendor_id: string; model: string; ports: string[] };
  version?: number;
  library_serial: string;
  namespace?: string | null;
  owner_epoch?: number | null;
  drive_level_ha?: boolean;
  monitor?: Record<string, unknown> | null;
  inventory_owner_current?: boolean;
  inventory?: {
    owner?: number;
    round?: number;
    observed_at?: string;
  } | null;
  inventory_age_seconds?: number | null;
  inventory_observation?: InventoryObservation | null;
  inventory_state?: InventoryState;
  inventory_collected_at?: string | null;
  logical_partitioning_enabled?: boolean | null;
  logical_library_count?: number;
  storage_slots?: StorageSlotItem[] | null;
  shared_ie_slots?: SharedIeSlotItem[] | null;
  robot_media?: RobotMediaItem[] | null;
  layout_complete?: boolean;
  firmware_version?: string | null;
  num_of_volumes?: number;
  num_of_drives?: number;
  nodes?: ClusterNodeInfo[];
  active_node?: number | null;
  execution_readiness?: string;
  name?: string;
  id?: string;
  serial?: string;
  changer_serial?: string;
  model?: string;
  scsi_vendor_id?: string;
  scsi_product_id?: string;
  scsi_firmware_revision?: string;
  drive_serials?: string[];
  num_of_ieslots?: number;
  num_of_slots?: number;
  host_device_name?: string;
  host_scsi_address?: string;
  host_device_node?: number;
  executor?: ClusterExecutorInfo | null;
  executor_ready?: boolean;
  applied_index?: number;
}

export interface AdminLibrariesResponse {
  version: number;
  items: LibrarySummary[];
}

export interface LibraryContextResponse {
  version: number;
  library_serial: string;
  namespace: string;
  window: {
    first_retained: number;
    accepting: number;
  };
}
