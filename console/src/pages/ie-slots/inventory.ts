import { fetchLibraryContext } from '@/services/api';
import { formatUserFacingError } from '@/services/http';
import {
  extractSharedIeSlots,
  getLibraryDetail,
  getLibraryDisplayName,
  resolveInventoryCollectedAt,
  resolveInventoryState,
} from '@/services/librariesApi';
import { listLogicalLibraries } from '@/services/logicalLibrariesApi';
import type { LogicalLibraryRecord } from '@/services/logicalLibrariesApi';
import { getPool, listLibraryPools } from '@/services/poolsApi';
import {
  buildMoveTapeMutation,
  getLibraryTape,
  isTapeInSharedIe,
  resolveTapePoolId,
  resolveTapePoolName,
  resolveTapePurpose,
  resolveTapeRevision,
  resolveTapeVolumeUuid,
  resolveTapePresence,
} from '@/services/tapesApi';
import type { EnrichedTape } from '@/services/tapesApi';
import type { LibrarySummary, SharedIeSlotItem } from '@/services/types';

export interface IeRow extends SharedIeSlotItem {
  serial: string;
  libraryName: string;
  namespace: string;
  observedAt: string | null;
  tape?: EnrichedTape;
  choices?: LogicalLibraryRecord[];
  problem?: string;
  stale: boolean;
}

export interface IeInventory {
  rows: IeRow[];
  missing: number;
  warning?: string;
  observedAt: string | null;
}

function checkScope(
  response: { library_serial: string; namespace: string },
  serial: string,
  namespace: string,
) {
  if (response.library_serial !== serial || !namespace || response.namespace !== namespace)
    throw new Error('查询结果与目标物理带库不一致，请刷新。');
}

async function readMedium(row: IeRow, signal: AbortSignal) {
  const { serial, namespace, barcode, address } = row;
  const response = await getLibraryTape(serial, namespace, barcode!, undefined, signal);
  checkScope(response, serial, namespace);
  const t = response.tape;
  if (
    !t ||
    t.barcode !== barcode ||
    (t.library_serial && t.library_serial !== serial) ||
    (t.namespace && t.namespace !== namespace) ||
    !isTapeInSharedIe(t) ||
    resolveTapePresence(t) !== 'observed' ||
    (t.address ?? t.location?.address) !== address ||
    (t.location?.address != null && t.location.address !== address) ||
    (t.assignment &&
      (t.assignment.barcode !== barcode ||
        (t.assignment.library && t.assignment.library !== serial) ||
        (t.assignment.namespace && t.assignment.namespace !== namespace) ||
        t.assignment.pool !== resolveTapePoolId(t))) ||
    t.inventory_observation?.owner_matches_current === false
  ) {
    throw new Error('磁带位置或身份已变化，请刷新库存。');
  }
  return t;
}

async function enrich(
  row: IeRow,
  logical: LogicalLibraryRecord[] | null,
  signal: AbortSignal,
): Promise<IeRow> {
  if (!row.barcode) return row;
  try {
    const tape = await readMedium(row, signal);
    const pool = resolveTapePoolId(tape);
    const cleaning = resolveTapePurpose(tape) === 'cleaning' || row.status === 'cleaning';
    const result: IeRow = {
      ...row,
      tape,
      status: cleaning ? 'cleaning' : row.status,
      pool_id: pool,
      pool_name: resolveTapePoolName(tape),
      logical_library_id: tape.logical_library_id,
      logical_library_name: tape.logical_library_name,
    };
    if (cleaning) return result;
    if (pool && !result.logical_library_id) {
      if (!logical) throw Error('无法核对磁带池的逻辑带库范围');
      const listed = await listLibraryPools(row.serial, row.namespace, {
        version: 1, library_serial: row.serial, namespace: row.namespace, items: logical,
      }, signal);
      if (listed.truncated) throw Error('存储池清单未读取完整');
      const match = listed.items.find((item) => item.id === pool);
      if (!match) throw Error('无法核对磁带池归属，请刷新。');
      const detail = await getPool(row.serial, row.namespace, pool, match.logical_library_id ?? undefined, { signal });
      checkScope(detail, row.serial, row.namespace);
      if (detail.pool.id !== pool || detail.pool.library_serial !== row.serial ||
          (detail.pool.logical_library_id ?? detail.logical_library ?? match.logical_library_id) !== match.logical_library_id)
        throw new Error('磁带池归属不一致，请刷新。');
      result.pool_name = detail.pool.name;
      result.logical_library_id =
        detail.pool.logical_library_id ??
        detail.logical_library ?? match.logical_library_id ??
        logical?.find((l) => l.pools?.some((p) => p.id === pool))?.id;
      result.logical_library_name = detail.pool.logical_library_name;
    }
    if (result.logical_library_id) {
      result.logical_library_name ??= logical?.find((l) => l.id === result.logical_library_id)?.name;
    } else if (!logical || (pool && logical.length)) {
      result.problem = '无法核对磁带所属的逻辑带库，请刷新。';
    } else if (!pool && logical.length) {
      result.choices = logical;
    }
    return result;
  } catch (e) {
    return { ...row, problem: formatUserFacingError(e) };
  }
}

function hasCurrentLogicalInventory(result: Awaited<ReturnType<typeof listLogicalLibraries>>) {
  const states = [result.inventory_state, result.inventory?.status].filter((state) => state != null);
  return states.length > 0 && states.every((state) => state === 'current');
}

export async function loadIeInventory(lib: LibrarySummary, signal: AbortSignal): Promise<IeInventory> {
  const serial = lib.library_serial;
  let ns = lib.namespace;
  if (!ns) {
    const context = await fetchLibraryContext(serial, signal);
    checkScope(context, serial, context.namespace);
    ns = context.namespace;
  }
  const response = await getLibraryDetail(serial, ns, signal);
  checkScope(response, serial, ns);
  const detail = response.library;
  if (
    detail.library_serial !== serial ||
    (detail.namespace && detail.namespace !== ns) ||
    (detail.inventory?.library_serial && detail.inventory.library_serial !== serial)
  )
    throw new Error('库存与目标物理带库不一致。');
  const observedAt = resolveInventoryCollectedAt(detail);
  const slots = extractSharedIeSlots(detail);
  const libraryName = getLibraryDisplayName(lib);
  let stale =
    resolveInventoryState(detail) !== 'current' ||
    detail.inventory_owner_current === false ||
    detail.inventory_observation?.owner_matches_current === false;
  if (!slots) {
    const count = detail.num_of_ieslots ?? lib.num_of_ieslots;
    return {
      rows: [],
      missing: count ?? 0,
      observedAt,
      warning:
        count === 0
          ? undefined
          : `${libraryName} 未提供完整的运维槽位布局，${count == null ? '槽位数量未知' : count + ' 个槽位状态未知'}。`,
    };
  }
  let logical: LogicalLibraryRecord[] | null = [];
  if (slots.some((slot) => slot.barcode && slot.status === 'data')) {
    try {
      const result = await listLogicalLibraries(serial, ns, signal);
      checkScope(result, serial, ns);
      stale ||= !hasCurrentLogicalInventory(result);
      logical = result.items;
      if (
        !logical.length &&
        (detail.logical_partitioning_enabled || result.logical_partitioning_enabled)
      )
        logical = null;
    } catch {
      logical = null;
    }
  }
  const rows: IeRow[] = slots.map((slot) => ({
    ...slot,
    serial,
    libraryName,
    namespace: ns,
    observedAt,
    stale,
  }));
  // Fetch only occupied I/E media, with bounded concurrency even on large libraries.
  for (let i = 0; i < rows.length; i += 6) {
    if (signal.aborted) throw new DOMException('请求已取消', 'AbortError');
    const batch = await Promise.all(rows.slice(i, i + 6).map((row) => enrich(row, logical, signal)));
    rows.splice(i, batch.length, ...batch);
  }
  return {
    rows,
    missing: 0,
    observedAt,
    warning: stale ? `${libraryName} 库存已过期，请先在物理带库页面重新盘点。` : undefined,
  };
}

export function moveBlock(row: IeRow): string | undefined {
  if (row.status === 'cleaning') return '清洗带不支持移入库内';
  if (row.problem) return row.problem;
  if (row.stale) return '库存已过期，请先重新盘点';
  if (!row.tape || !row.barcode || row.status !== 'data') return '当前没有可移动的数据带';
  if (row.tape.task_id) return '磁带已有进行中的任务';
  if (row.pool_id && (!resolveTapeRevision(row.tape) || !resolveTapeVolumeUuid(row.tape)))
    return '缺少磁带归属信息，请刷新';
  return undefined;
}

export async function prepareReturn(row: IeRow, target: string | undefined, signal: AbortSignal) {
  const blocked = moveBlock(row);
  if (blocked || !row.tape || !row.barcode) throw new Error(blocked);
  if (row.choices && !row.choices.some((l) => l.id === target)) throw new Error('请选择目标逻辑带库');
  const { serial, namespace, barcode } = row;
  const context = await fetchLibraryContext(serial, signal);
  checkScope(context, serial, namespace);
  const [physical, logical] = await Promise.all([
    getLibraryDetail(serial, namespace, signal),
    listLogicalLibraries(serial, namespace, signal),
  ]);
  checkScope(physical, serial, namespace);
  checkScope(logical, serial, namespace);
  if (physical.library.library_serial !== serial ||
      (physical.library.namespace && physical.library.namespace !== namespace) ||
      resolveInventoryState(physical.library) !== 'current' ||
      !extractSharedIeSlots(physical.library)) {
    throw Error('带库库存不可用，请重新盘点');
  }
  if (!hasCurrentLogicalInventory(logical)) {
    throw Error('库存已过期，请先重新盘点');
  }
  const targetScope = row.logical_library_id ?? target;
  if (targetScope ? !logical.items.some((item) => item.id === targetScope)
    : logical.items.length > 0 || logical.logical_partitioning_enabled) {
    throw Error('逻辑带库范围已变化，请刷新后重新确认');
  }
  const tape = await readMedium(row, signal);
  if (
    resolveTapePurpose(tape) !== 'data' ||
    tape.task_id ||
    resolveTapePoolId(tape) !== row.pool_id ||
    resolveTapeVolumeUuid(tape) !== resolveTapeVolumeUuid(row.tape) ||
    resolveTapeRevision(tape) !== resolveTapeRevision(row.tape) ||
    tape.logical_library_id !== row.tape.logical_library_id
  )
    throw new Error('磁带状态或归属已变化，请刷新后重新确认。');
  return buildMoveTapeMutation({
    serial,
    namespace,
    barcode,
    epoch: context.window.accepting,
    source: tape.address,
    destination: 'homeslot',
    pool: row.pool_id ?? null,
    volume: resolveTapeVolumeUuid(tape),
    revision: resolveTapeRevision(tape),
    logicalLibrary: row.logical_library_id ?? target,
  });
}
