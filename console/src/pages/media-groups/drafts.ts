import { mockMode } from '@/services/mockMode';
import { apiRequest, formatUserFacingError } from '@/services/http';
import { useState, useEffect, useRef } from 'react';
import { message } from 'antd';
import { formatCapacityBytes } from '@/services/tapesApi';
import type { Cell } from '../library-manage/inventory';

export interface Group {
  name: string;
  serial: string;
  namespace: string;
  previewAt?: string;
  logicalId?: string;
  logicalName?: string;
  tapes: Cell[];
}
export interface Plan {
  name: string;
  groups: string[];
  bound?: boolean;
}
export interface Drafts {
  groups: Group[];
  pools: Plan[];
}
const key = 'tape-vault.resource-drafts.v1';
export function readDrafts(): Drafts {
  const raw = localStorage.getItem(key);
  const drafts = raw === null ? { groups: [], pools: [] } : JSON.parse(raw);
  if (!Array.isArray(drafts?.groups) || !Array.isArray(drafts?.pools)) throw Error('草稿格式错误');
  validate(drafts);
  return drafts;
}
export function poolCapacity(p: Plan, groups: Group[]) {
  const totals = p.groups.map((id) => {
    let total = 0;

    const group = groups.find((g) => g.name === id);
    if (!group?.tapes.length) return null;
    for (const tape of group.tapes) {
      if (tape.bytes == null) return null;
      total += tape.bytes;
    }
    return total;
  });
  if (!totals.length || totals.includes(null)) return { raw: '容量未知', usable: '容量未知' };
  const bytes = totals.filter((n): n is number => n !== null);
  return {
    raw: formatCapacityBytes(bytes.reduce((a, b) => a + b, 0)),
    usable: formatCapacityBytes(Math.min(...bytes)),
  };
}

export function validate(d: Drafts, previous?: Drafts) {
  const occupied = new Set<string>(),
    groups = new Set<string>(),
    used = new Set<string>(),
    pools = new Set<string>();
  for (const g of d.groups) {
    if (!g.name.trim() || groups.has(g.name) || !g.tapes.length || !g.serial || !g.namespace)
      throw Error('请核对介质组名称和成员');
    groups.add(g.name);
    for (const t of g.tapes) {
      const k = JSON.stringify([g.serial, g.namespace, t.barcode]);
      if (!t.barcode || t.reason || t.zone !== '存储槽' || occupied.has(k))
        throw Error('磁带不可用或已加入其他介质组，请重新选择');
      occupied.add(k);
    }
  }
  for (const p of d.pools) {
    if (!p.name.trim() || pools.has(p.name) || !p.groups.length)
      throw Error('请核对存储池名称和成员');
    if (p.groups.length > 3) throw Error('存储池仅支持 1 至 3 个副本');
    const old = previous?.pools.find((v) => v.name === p.name);
    if (old && old.groups.length !== p.groups.length) throw Error('存储池创建后不可更改副本数');
    pools.add(p.name);
    for (const name of p.groups) {
      if (!groups.has(name) || used.has(name)) throw Error('介质组缺失或已被存储池引用');
      used.add(name);
    }
  }
}
type Preview = { revision: string; resources: Drafts };
export function useDrafts() {
  const revision = useRef('');
  const [busy, loading] = useState(mockMode);
  const [error, fail] = useState('');
  const [d, set] = useState<Drafts>({ groups: [], pools: [] });
  useEffect(() => {
    if (mockMode) {
      const ctrl = new AbortController();
      void apiRequest<Preview>('/mock/resources', { signal: ctrl.signal })
        .then(({ data }) => {
          if (ctrl.signal.aborted) return;
          revision.current = data.revision;
          set(data.resources);
        })
        .catch((e) => {
          if (!ctrl.signal.aborted) fail(formatUserFacingError(e));
        })
        .finally(() => {
          if (!ctrl.signal.aborted) loading(false);
        });
      return () => ctrl.abort();
    }
    const reload = (e: StorageEvent) => {
      if (e.key && e.key !== key) return;
      refresh();
    };
    const refresh = () => {
      try {
        set(readDrafts());
        fail('');
      } catch {
        fail('无法读取本地草稿，请检查浏览器存储权限和草稿格式，修复后刷新页面。');
      }
    };
    refresh();
    window.addEventListener('storage', reload);
    return () => window.removeEventListener('storage', reload);
  }, []);
  const save = async (next: Drafts) => {
    if (mockMode) {
      if (!revision.current || busy) return false;
      loading(true);
      try {
        validate(next, d);
        const { data } = await apiRequest<Preview>('/mock/resources', {
          method: 'PUT',
          body: { revision: revision.current, resources: next },
        });
        revision.current = data.revision;
        set(data.resources);
        message.success('模拟数据已更新');
        return true;
      } catch (e) {
        message.error(formatUserFacingError(e));
        return false;
      } finally {
        loading(false);
      }
    }
    try {
      const current = readDrafts();
      if (JSON.stringify(d) !== JSON.stringify(current)) {
        set(current);
        throw Error('草稿已变更，请重新核对');
      }
      validate(next, d);
      localStorage.setItem(key, JSON.stringify(next));
      set(next);
      return true;
    } catch (e) {
      message.error(e instanceof Error ? e.message : '无法保存草稿');
      return false;
    }
  };
  return { d, save, busy, error };
}
export function capacity(cells: Cell[]) {
  const known = cells.filter((t) => t.bytes != null);
  return known.length
    ? formatCapacityBytes(known.reduce((total, t) => total + t.bytes!, 0)) +
        (known.length === cells.length ? '' : `（已知 ${known.length}/${cells.length}）`)
    : '容量未知';
}
export function types(cells: Cell[]) {
  const counts = new Map<string, number>();
  for (const t of cells) {
    const m = t.media || '未知';
    counts.set(m, (counts.get(m) || 0) + 1);
  }
  return Array.from(counts, ([m, n]) => m + ' × ' + n).join(' · ');
}
