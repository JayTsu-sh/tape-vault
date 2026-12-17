import { useCallback, useEffect, useState } from 'react';
import {
  getLibraryDetail,
  extractStorageSlots,
  extractSharedIeSlots,
  resolveInventoryState,
} from '@/services/librariesApi';
import type { LibraryDetailView } from '@/services/librariesApi';
import { listLogicalLibraries } from '@/services/logicalLibrariesApi';
import type { LogicalLibraryRecord } from '@/services/logicalLibrariesApi';
import type { LibrarySummary } from '@/services/types';
import { formatUserFacingError, isReadOnlyConsole } from '@/services/http';
import { resolveTapeLocationKind, resolveTapeLocationAddress, resolveTapeVolumeUuid } from '@/services/tapesApi';
import { loadInventory, mediaType, unavailableReason } from '../pools/PoolTapePicker';

export type Cell = {
  zone: '驱动器' | '存储槽' | '运维槽位';
  label: string;
  address: number;
  barcode?: string | null;
  status: string;
  reason?: string;
  media?: string;
  bytes?: number;
  volume?: string | null;
  enabled?: boolean;
};
export type Snapshot = {
  lib: LibraryDetailView;
  logical: LogicalLibraryRecord[];
  list?: import('@/services/logicalLibrariesApi').LogicalLibraryListResponse;
  stale: boolean;
  scopeBlock?: string;
  previewAt?: string;
};
export function storageCells(lib: LibraryDetailView): Cell[] | null {
  const inv = lib.inventory;
  const raw = extractStorageSlots(lib);
  if (lib.layout_complete === false || inv?.slot_layout?.layout_complete === false) return null;
  if (raw) {
    if (
      (lib.num_of_slots != null && lib.num_of_slots !== raw.length) ||
      new Set(raw.map((s) => s.address)).size !== raw.length
    )
      return null;
    return raw.map((s) => ({
      zone: '存储槽',
      address: s.address,
      label: String(s.display_index),
      barcode: s.barcode,
      status: s.reserved
        ? '已预留'
        : s.status === 'empty'
          ? '空闲'
          : s.status === 'unknown'
            ? '未知'
            : s.status === 'cleaning'
              ? '清洗带'
              : '已占用',
    }));
  }
  const start = inv?.slot_layout?.storage_start,
    n = inv?.num_of_slots ?? lib.num_of_slots;
  if (
    typeof start !== 'number' ||
    !Number.isInteger(start) ||
    start < 0 ||
    typeof n !== 'number' ||
    !Number.isInteger(n) ||
    n < 0 ||
    n + start > 65536 ||
    !Array.isArray(inv?.volumes) ||
    (lib.num_of_slots != null && lib.num_of_slots !== n)
  )
    return null;
  const result = Array.from({ length: n }, (_, i): Cell => ({
    zone: '存储槽',
    label: String(i + 1),
    address: start + i,
    status: '空闲',
  }));
  const seen = new Set<string>();
  for (const v of inv.volumes) {
    if (typeof v.address !== 'number' || !Number.isInteger(v.address)) return null;
    const cell = result[v.address - start];
    if (v.element_type !== 2) {
      if (cell) return null;
      continue;
    }
    if (!cell || cell.barcode || typeof v.barcode !== 'string' || !v.barcode || seen.has(v.barcode))
      return null;
    seen.add(v.barcode);
    cell.barcode = v.barcode;
    cell.status = v.medium_type === 2 ? '清洗带' : '已占用';
  }
  return result;
}
export function zones(lib: LibraryDetailView, logical?: LogicalLibraryRecord) {
  const drives = (lib.inventory?.drives ?? []).flatMap((d): Cell[] =>
    typeof d.serial === 'string' &&
    typeof d.address === 'number' &&
    (!logical || logical.resources.drives.includes(d.serial))
      ? [
          {
            zone: '驱动器',
            address: d.address,
            label: d.serial,
            barcode: typeof d.barcode === 'string' ? d.barcode : null,
            enabled: typeof d.enabled === 'boolean' ? d.enabled : undefined,
            status: d.enabled === false ? '已禁用'
              : d.barcode === null ? '空闲'
              : typeof d.barcode === 'string' && d.barcode.trim() ? '已装载' : '未知',
          },
        ]
      : [],
  );
  const allowed = logical && new Set(logical.resources.storage_slots);
  const storage = storageCells(lib)?.filter((s) => !allowed || allowed.has(s.address));
  const ie = extractSharedIeSlots(lib)?.map((s): Cell => ({
    zone: '运维槽位',
    address: s.address,
    label: 'IE-' + String(s.display_index).padStart(2, '0'),
    barcode: s.barcode,
    status: { empty: '空闲', data: '已占用', cleaning: '清洗带', unknown: '未知', reserved: '已预留' }[
      s.status
    ],
  }));
  return { drives, storage, ie };
}
export async function readScope(summary: LibrarySummary, signal: AbortSignal): Promise<Snapshot> {
  const { library_serial: serial, namespace: ns } = summary;
  if (!ns) throw Error('带库信息不完整，请刷新');
  const ls = await listLogicalLibraries(serial, ns, signal);
  if (
    ls.library_serial !== serial ||
    ls.namespace !== ns ||
    !Array.isArray(ls.items) ||
    ls.items.some(
      (l) =>
        !l.id ||
        !l.resources ||
        !Array.isArray(l.resources.drives) ||
        !Array.isArray(l.resources.storage_slots) ||
        (l.library_serial && l.library_serial !== serial),
    )
  )
    throw Error('无法核对逻辑带库范围');
  const d = await getLibraryDetail(serial, ns, signal),
    lib = d.library;
  if (
    d.library_serial !== serial ||
    d.namespace !== ns ||
    lib.library_serial !== serial ||
    (lib.namespace && lib.namespace !== ns) ||
    (lib.inventory?.library_serial && lib.inventory.library_serial !== serial)
  )
    throw Error('带库库存不匹配');
  const scopeBlock = !ls.items.length && (
    ls.logical_partitioning_enabled !== false || summary.logical_partitioning_enabled ||
    lib.logical_partitioning_enabled || Number(summary.logical_library_count) > 0 ||
    Number(lib.logical_library_count) > 0
  ) ? '逻辑划分状态未知或尚无可用逻辑带库，禁止按物理库选带' : undefined;
  if (!scopeBlock && isReadOnlyConsole() && lib.inventory?.volumes && !ls.items.length) {
    const tapes = await loadInventory(serial, ns, undefined, signal);
    lib.inventory.volumes = lib.inventory.volumes.map(v => {
      const tape = tapes.find(t => t.barcode === v.barcode && t.address === v.address);
      return tape ? { ...tape, ...v } : v;
    });
  }
  const state = ls.inventory_state ?? ls.inventory?.status;
  const previewAt =
    state === 'stale' &&
    lib.inventory?.observed_at &&
    Number.isFinite(Date.parse(lib.inventory.observed_at))
      ? lib.inventory.observed_at
      : undefined;
  return {
    lib,
    logical: ls.items,
    scopeBlock,
    list: ls,
    previewAt,
    stale:
      resolveInventoryState(lib) !== 'current' ||
      lib.inventory_owner_current === false ||
      lib.inventory_observation?.owner_matches_current === false ||
      Boolean(state && state !== 'current' && !previewAt),
  };
}
export function useSnapshot(summary?: LibrarySummary) {
  const [data, set] = useState<Snapshot>(),
    [error, fail] = useState(''),
    [revision, refresh] = useState(0);
  useEffect(() => {
    const c = new AbortController();
    set(undefined);
    fail('');
    if (summary)
      void readScope(summary, c.signal)
        .then((v) => {
          if (!c.signal.aborted) set(v);
        })
        .catch((e) => {
          if (!c.signal.aborted) fail(formatUserFacingError(e));
        });
    return () => c.abort();
  }, [summary, revision]);
  return {
    data: data?.lib.library_serial === summary?.library_serial ? data : undefined,
    error,
    reload: useCallback(() => refresh((v) => v + 1), []),
  };
}
export async function candidates(snapshot: Snapshot, id: string, ns: string, signal: AbortSignal) {
  if (snapshot.scopeBlock) throw Error(snapshot.scopeBlock);
  const logical = snapshot.logical.find((l) => l.id === id);
  if ((snapshot.logical.length || id) && !logical) throw Error('请选择有效的逻辑带库');
  if (snapshot.stale) throw Error('库存已过期，请先盘点');
  const slots = zones(snapshot.lib, logical).storage;
  if (!slots) throw Error('暂无完整的存储槽布局，请刷新库存');
  const tapes = await loadInventory(snapshot.lib.library_serial, ns, logical?.id, signal);
  const map = new Map(tapes.map((t) => [t.barcode, t]));
  return slots.map((cell): Cell => {
    if (!cell.barcode) return cell;
    const t = map.get(cell.barcode);
    if (
      !t ||
      t.inventory_observation?.owner_matches_current === false ||
      resolveTapeLocationKind(t) !== 'homeslot' ||
      resolveTapeLocationAddress(t) !== cell.address ||
      (!logical && t.logical_library_id)
    )
      return { ...cell, reason: '位置或归属未确认' };
    const reason =
      cell.status !== '已占用' ? cell.status : (unavailableReason(t, 'none', logical) ?? undefined);
    return {
      ...cell,
      reason,
      media: mediaType(t),
      bytes: t.capacity_unit === 'bytes' && typeof t.usable === 'number' ? t.usable : undefined,
      volume: resolveTapeVolumeUuid(t),
    };
  });
}

export function belongs(cell: Cell, logical: LogicalLibraryRecord) {
  if (cell.zone === '运维槽位') return false;
  return cell.zone === '驱动器'
    ? logical.resources.drives.includes(cell.label)
    : logical.resources.storage_slots.includes(cell.address);
}
export function ownerOf(cell: Cell, logical: LogicalLibraryRecord[]) {
  return logical.find((l) => belongs(cell, l));
}
export function compatibleScope(a: Cell, b: Cell, snapshot: Snapshot) {
  if (!snapshot.logical.length) return !snapshot.scopeBlock && !snapshot.lib.logical_partitioning_enabled;
  const owner = ownerOf(a, snapshot.logical);
  return !!owner && belongs(b, owner);
}
