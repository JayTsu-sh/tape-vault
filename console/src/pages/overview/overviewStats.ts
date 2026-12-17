import { storageCells } from '../library-manage/inventory';
import { resolveDriveMountState } from '@/services/drivesApi';
import type { DriveItem } from '@/services/drivesApi';
import {
  computeSharedIeSummary,
  resolveInventoryCollectedAt,
  resolveInventoryState,
} from '@/services/librariesApi';
import type { LibraryDetailView, SharedIeSummary } from '@/services/librariesApi';
import type { LogicalLibraryRecord } from '@/services/logicalLibrariesApi';
import type { PoolRecord } from '@/services/poolsApi';
import { resolveTapePresence, resolveTapePoolId, resolveTapePoolName } from '@/services/tapesApi';
import type { EnrichedTape } from '@/services/tapesApi';
import type { ManagementTask } from '@/services/tasksApi';
import type { InventoryState, LibrarySummary } from '@/services/types';

export interface PerLibraryOverviewData {
  library: LibrarySummary;
  detail: LibraryDetailView | null;
  logicalLibraries: LogicalLibraryRecord[];
  logicalLibrariesKnown: boolean;
  drives: DriveItem[];
  drivesKnown: boolean;
  tapes: EnrichedTape[];
  tapesKnown: boolean;
  tapesTruncated: boolean;
  pools: PoolRecord[];
  poolsKnown: boolean;
  poolsTruncated: boolean;
  tasks: ManagementTask[];
  tasksKnown: boolean;
  tasksTruncated: boolean;
}

export interface CapacityOverviewStats {
  validTapeCount: number;
  totalObservedDataTapes: number;
  totalUsableBytes: number;
  totalUsedBytes: number;
  utilizationPercent: number | null;
}

export interface TapeAllocationStats {
  observedTotal: number;
  pooledData: number;
  unpooledData: number;
  unknownOwnershipData: number;
  cleaningObserved: number;
  notObservedPooled: number;
}

export interface DriveMountStats {
  total: number;
  loaded: number;
  empty: number;
  unknown: number;
}

export interface StorageSlotStats {
  collected: boolean;
  occupied: number | null;
  total: number | null;
}

export interface OverviewAggregate {
  totalPhysicalLibraries: number;
  loadedPhysicalLibraries: number;
  failedPhysicalLibraries: number;
  collectedLibraries: number;
  uncollectedLibraries: number;
  allUncollected: boolean;
  latestInventoryCollectedAt: string | null;
  aggregateInventoryState: InventoryState | null;
  logicalLibraryCount: number | null;
  driveCount: number | null;
  inventoryTapeCount: number | null;
  ordinaryPoolCount: number | null;
  runningTaskCount: number | null;
  tapeDetailsKnown: boolean;
  incompleteSections: string[];
  hasTruncatedData: boolean;
  capacity: CapacityOverviewStats;
  tapeAllocation: TapeAllocationStats;
  driveMount: DriveMountStats;
  storageSlots: StorageSlotStats;
  sharedIeSlots: SharedIeSummary;
  recentTasks: ManagementTask[];
}

export function isCleaningTape(tape: EnrichedTape): boolean {
  return tape.purpose === 'cleaning' || tape.cleaning === true;
}

function extractValidCapacitySample(tape: EnrichedTape): { usable: number; used: number } | null {
  if (isCleaningTape(tape)) {
    return null;
  }
  const source = typeof tape.capacity_source === 'string' ? tape.capacity_source.toLowerCase() : '';
  if (source === 'unknown' || source === 'inferred') {
    return null;
  }

  const usable = typeof tape.usable === 'number' && Number.isFinite(tape.usable) ? tape.usable : null;
  const used = typeof tape.used === 'number' && Number.isFinite(tape.used) ? tape.used : null;
  const available =
    typeof tape.available === 'number' && Number.isFinite(tape.available) ? tape.available : null;

  if (usable !== null && usable > 0) {
    if (used !== null && used >= 0 && used <= usable) {
      return { usable, used };
    }
    if (available !== null && available >= 0 && available <= usable) {
      return { usable, used: usable - available };
    }
    return null;
  }

  if (used !== null && used >= 0 && available !== null && available >= 0 && used + available > 0) {
    return { usable: used + available, used };
  }

  return null;
}

export function sortRecentTasks(tasks: ManagementTask[], limit = 10): ManagementTask[] {
  const withTime: ManagementTask[] = [];
  const withoutTime: ManagementTask[] = [];

  for (const task of tasks) {
    if (
      typeof task.created_at_millis === 'number' &&
      Number.isFinite(task.created_at_millis) &&
      task.created_at_millis > 0
    ) {
      withTime.push(task);
    } else {
      withoutTime.push(task);
    }
  }

  withTime.sort((a, b) => b.created_at_millis - a.created_at_millis);
  return [...withTime, ...withoutTime].slice(0, limit);
}

export function computeOverviewAggregate(
  scopedLibraries: LibrarySummary[],
  loadedBySerial: Record<string, PerLibraryOverviewData>,
  failedSerials: string[],
): OverviewAggregate {
  const failedSet = new Set(failedSerials);
  const loadedEntries: PerLibraryOverviewData[] = [];

  for (const lib of scopedLibraries) {
    if (failedSet.has(lib.library_serial)) {
      continue;
    }
    const entry = loadedBySerial[lib.library_serial];
    if (entry) {
      loadedEntries.push(entry);
    }
  }

  let collectedLibraries = 0;
  let uncollectedLibraries = 0;
  let anyStale = false;
  let latestCollectedMs = -1;
  let latestInventoryCollectedAt: string | null = null;

  let logicalLibraryCount = 0;
  let anyLogicalKnown = false;

  let driveCount = 0;
  let anyDriveKnown = false;

  let ordinaryPoolCount = 0;
  let anyPoolKnown = false;

  let runningTaskCount = 0;
  let tasksKnown = false;
  let tapeDetailsKnown = false;
  const incompleteSections = new Set<string>();
  let hasTruncatedData = false;

  let validTapeCount = 0;
  let totalObservedDataTapes = 0;
  let totalUsableBytes = 0;
  let totalUsedBytes = 0;

  let observedTotal = 0;
  let pooledData = 0;
  let unpooledData = 0;
  let unknownOwnershipData = 0;
  let cleaningObserved = 0;
  let notObservedPooled = 0;
  let anyTapeInventoryKnown = false;

  let driveLoaded = 0;
  let driveEmpty = 0;
  let driveUnknown = 0;

  let storageCollected = false;
  let storageTotal = 0;
  let storageOccupied = 0;
  let storageOccupiedKnown = true;

  const allTasks: ManagementTask[] = [];
  const mergedLibraryViews: Array<Partial<LibraryDetailView> | Partial<LibrarySummary>> = [];
  const seenPhysicalSerials = new Set<string>();

  for (const entry of loadedEntries) {
    const mergedLib: Partial<LibraryDetailView> = {
      ...entry.library,
      ...(entry.detail ?? {}),
      library_serial: entry.library.library_serial,
    };

    if (seenPhysicalSerials.has(entry.library.library_serial)) {
      continue;
    }
    seenPhysicalSerials.add(entry.library.library_serial);
    mergedLibraryViews.push(mergedLib);

    const invState = resolveInventoryState(mergedLib as LibrarySummary);
    const collectedAt = resolveInventoryCollectedAt(mergedLib as LibrarySummary);

    if (invState === 'uncollected') {
      uncollectedLibraries += 1;
    } else {
      collectedLibraries += 1;
      if (invState === 'stale') {
        anyStale = true;
      }
      if (collectedAt) {
        const ms = Date.parse(collectedAt);
        if (Number.isFinite(ms) && ms > latestCollectedMs) {
          latestCollectedMs = ms;
          latestInventoryCollectedAt = collectedAt;
        } else if (!latestInventoryCollectedAt) {
          latestInventoryCollectedAt = collectedAt;
        }
      }
    }

    if (!entry.logicalLibrariesKnown && mergedLib.logical_library_count == null)
      incompleteSections.add('逻辑带库');
    if (!entry.poolsKnown) incompleteSections.add('磁带池');
    if (!entry.tasksKnown) incompleteSections.add('任务');

    // Logical libraries
    if (entry.logicalLibrariesKnown) {
      anyLogicalKnown = true;
      logicalLibraryCount += entry.logicalLibraries.length;
    } else if (typeof mergedLib.logical_library_count === 'number') {
      anyLogicalKnown = true;
      logicalLibraryCount += mergedLib.logical_library_count;
    }

    // Ordinary pools (never mix replicated parent pools)
    if (entry.poolsKnown) {
      anyPoolKnown = true;
      ordinaryPoolCount += entry.pools.length;
      if (entry.poolsTruncated) {
        hasTruncatedData = true;
      }
    }

    // Tasks
    if (entry.tasksKnown) {
      tasksKnown = true;
      hasTruncatedData ||= entry.tasksTruncated;
      for (const task of entry.tasks) {
        allTasks.push(task);
        if (task.status === 'running') {
          runningTaskCount += 1;
        }
      }
    }

    // Inventory-dependent metrics: skip uncollected libraries
    if (invState === 'uncollected') {
      continue;
    }

    if (!entry.drivesKnown) incompleteSections.add('驱动器');
    if (!entry.tapesKnown) incompleteSections.add('磁带');
    // Drives
    if (entry.drivesKnown) {
      anyDriveKnown = true;
      const seenDrives = new Set<string>();
      for (const drv of entry.drives) {
        if (seenDrives.has(drv.serial)) {
          continue;
        }
        seenDrives.add(drv.serial);
        driveCount += 1;
        const bucket = resolveDriveMountState(drv);
        if (bucket === 'loaded') {
          driveLoaded += 1;
        } else if (bucket === 'empty') {
          driveEmpty += 1;
        } else {
          driveUnknown += 1;
        }
      }
    } else if (typeof mergedLib.num_of_drives === 'number') {
      anyDriveKnown = true;
      driveCount += mergedLib.num_of_drives;
      driveUnknown += mergedLib.num_of_drives;
    }

    // Storage slots (deduplicated per physical library)
    const storageSlots = storageCells({ ...mergedLib, library_serial: entry.library.library_serial });
    if (storageSlots !== null) {
      storageCollected = true;
      storageTotal += storageSlots.length;
      storageOccupiedKnown &&= storageSlots.every((slot) => slot.status !== '未知');
      storageOccupied += storageSlots.filter(
        (slot) => ['已占用', '清洗带', '已预留'].includes(slot.status),
      ).length;
    } else if (typeof mergedLib.num_of_slots === 'number') {
      storageCollected = true;
      storageTotal += mergedLib.num_of_slots;
      if (mergedLib.num_of_slots > 0) {
        storageOccupiedKnown = false;
      }
    }

    // Tapes
    if (entry.tapesKnown) {
      tapeDetailsKnown = true;
      anyTapeInventoryKnown = true;
      if (entry.tapesTruncated) {
        hasTruncatedData = true;
      }
      const seenBarcodes = new Set<string>();
      for (const tape of entry.tapes) {
        if (seenBarcodes.has(tape.barcode)) {
          continue;
        }
        seenBarcodes.add(tape.barcode);

        const hasPool = Boolean(resolveTapePoolId(tape) || resolveTapePoolName(tape));
        const presence = resolveTapePresence(tape);
        if (presence === 'unknown') {
          incompleteSections.add('磁带库存');
          continue;
        }

        // Pooled but not_observed tapes are NOT counted in in-library inventory
        if (presence === 'not_observed') {
          if (hasPool) {
            notObservedPooled += 1;
          }
          continue;
        }

        observedTotal += 1;

        if (isCleaningTape(tape)) {
          cleaningObserved += 1;
          continue;
        }

        totalObservedDataTapes += 1;
        if (hasPool) {
          pooledData += 1;
        } else if (
          tape.assignment === undefined &&
          tape.pool === undefined &&
          tape.pool_id === undefined
        ) {
          unknownOwnershipData += 1;
        } else {
          unpooledData += 1;
        }

        const sample = extractValidCapacitySample(tape);
        if (sample) {
          validTapeCount += 1;
          totalUsableBytes += sample.usable;
          totalUsedBytes += sample.used;
        }
      }
    } else if (typeof mergedLib.num_of_volumes === 'number') {
      anyTapeInventoryKnown = true;
      observedTotal += mergedLib.num_of_volumes;
    }
  }

  const sharedIeSlots = computeSharedIeSummary(mergedLibraryViews);
  const allUncollected = loadedEntries.length > 0 && collectedLibraries === 0;

  let aggregateInventoryState: InventoryState | null = null;
  if (loadedEntries.length > 0) {
    if (allUncollected) {
      aggregateInventoryState = 'uncollected';
    } else if (anyStale) {
      aggregateInventoryState = 'stale';
    } else {
      aggregateInventoryState = 'current';
    }
  }

  const utilizationPercent = totalUsableBytes > 0 ? (totalUsedBytes / totalUsableBytes) * 100 : null;

  return {
    totalPhysicalLibraries: scopedLibraries.length,
    loadedPhysicalLibraries: loadedEntries.length,
    failedPhysicalLibraries: failedSerials.filter((s) =>
      scopedLibraries.some((lib) => lib.library_serial === s),
    ).length,
    collectedLibraries,
    uncollectedLibraries,
    allUncollected,
    latestInventoryCollectedAt,
    aggregateInventoryState,
    logicalLibraryCount: anyLogicalKnown ? logicalLibraryCount : null,
    driveCount: allUncollected ? null : anyDriveKnown ? driveCount : null,
    inventoryTapeCount: allUncollected ? null : anyTapeInventoryKnown ? observedTotal : null,
    ordinaryPoolCount: anyPoolKnown ? ordinaryPoolCount : null,
    runningTaskCount: tasksKnown ? runningTaskCount : null,
    tapeDetailsKnown,
    incompleteSections: Array.from(incompleteSections),
    hasTruncatedData,
    capacity: {
      validTapeCount,
      totalObservedDataTapes,
      totalUsableBytes,
      totalUsedBytes,
      utilizationPercent,
    },
    tapeAllocation: {
      observedTotal,
      pooledData,
      unpooledData,
      unknownOwnershipData,
      cleaningObserved,
      notObservedPooled,
    },
    driveMount: {
      total: driveLoaded + driveEmpty + driveUnknown,
      loaded: driveLoaded,
      empty: driveEmpty,
      unknown: driveUnknown,
    },
    storageSlots: {
      collected: storageCollected,
      occupied: storageCollected && storageOccupiedKnown ? storageOccupied : null,
      total: storageCollected ? storageTotal : null,
    },
    sharedIeSlots,
    recentTasks: sortRecentTasks(allTasks, 8),
  };
}
