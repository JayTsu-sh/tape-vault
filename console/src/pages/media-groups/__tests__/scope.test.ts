import { candidates, readScope, storageCells, zones } from '../../library-manage/inventory';
import type { Cell } from '../../library-manage/inventory';
import { validate, capacity, poolCapacity } from '../drafts';
const scope = { library_serial: 'A', namespace: 'ns' };
const logical = {
  name: 'L',
  id: 'L1',
  revision: 1,
  version: 1,
  resources: { storage_slots: [201, 202], drives: ['D1'] },
};
const library = {
  ...scope,
  num_of_slots: 3,
  num_of_ieslots: 1,
  inventory: {
    slot_layout: { storage_start: 201, ie_start: 91 },
    volumes: [
      { element_type: 2, address: 201, barcode: '001L8' },
      { element_type: 2, address: 202, barcode: '002L9' },
      { element_type: 3, address: 91, barcode: '003L7' },
      { element_type: 2, address: 203, barcode: '004L8' },
    ],
  },
};
const signal = new AbortController().signal;
const original = global.fetch;
afterEach(() => {
  global.fetch = original;
});
function mock(items: unknown[], enabled: boolean | null = false, status = 'current', observed_at?: string) {
  const requests = jest.fn(async (url: string, init?: RequestInit) => {
    const body = url.includes('logical-libraries')
      ? { items, logical_partitioning_enabled: enabled ?? undefined, inventory: { status } }
      : url.endsWith('/library')
        ? { library: { ...library, inventory: { ...library.inventory, observed_at } } }
        : {
            items: library.inventory.volumes.map((v) => ({
              ...scope,
              ...v,
              location_kind: 'homeslot',
              presence: 'observed',
            })),
          };
    return {
      ok: true,
      status: 200,
      headers: new Headers({ 'content-type': 'application/json' }),
      text: async () => JSON.stringify({ ...scope, ...body }),
    };
  });
  global.fetch = requests as unknown as typeof fetch;
  return requests;
}
it('requires a logical scope and keeps shared I/E visible while restricting data slots', async () => {
  const calls = mock([logical]);
  const s = await readScope(scope, signal);
  await expect(candidates(s, '', 'ns', signal)).rejects.toThrow('逻辑带库');
  expect(calls).toHaveBeenCalledTimes(2);
  expect(zones(library, logical).ie?.[0].barcode).toBe('003L7');
  const cells = await candidates(s, 'L1', 'ns', signal);
  expect(cells.map((t) => t.barcode)).toEqual(['001L8', '002L9']);
  expect(cells.every((t) => !t.reason)).toBe(true);
  expect(JSON.stringify(calls.mock.calls[2][1]?.headers)).toContain('L1');
});
it('does not fall back to physical inventory on empty enabled partition or failed request', async () => {
  const calls = mock([], true);
  const snapshot = await readScope(scope, signal);
  expect(snapshot.lib.library_serial).toBe('A');
  await expect(candidates(snapshot, '', 'ns', signal)).rejects.toThrow('逻辑划分');
  calls.mockRejectedValueOnce(Error('failed'));
  await expect(readScope(scope, signal)).rejects.toThrow();
  expect(calls.mock.calls.some(([url]) => url.includes('/tapes'))).toBe(false);
});
it('旧服务未返回划分标志时仍可看拓扑，但不能查询物理库选带', async () => {
  const calls = mock([], null);
  const snapshot = await readScope(scope, signal);
  expect(zones(snapshot.lib).storage).toHaveLength(3);
  await expect(candidates(snapshot, '', 'ns', signal)).rejects.toThrow('逻辑划分');
  expect(calls.mock.calls.some(([url]) => url.includes('/tapes'))).toBe(false);
});
it('uses unpartitioned physical inventory and rejects incomplete layouts', async () => {
  mock([]);
  expect(await candidates(await readScope(scope, signal), '', 'ns', signal)).toHaveLength(3);
  expect(storageCells({ ...library, num_of_slots: 2 })).toBeNull();
  expect(storageCells({ ...library, inventory: {} })).toBeNull();
});
it('allows mixed generations and cross-library plans while excluding duplicate assignments', () => {
  const tapes: Cell[] = storageCells(library)!.slice(0, 2);
  const a = { name: 'A', serial: 'A', namespace: 'ns', tapes };
  const b = { ...a, name: 'B', serial: 'B' };
  const pool = { name: 'p', groups: ['A', 'B'] };
  expect(() => validate({ groups: [a, b], pools: [pool] })).not.toThrow();
  expect(() => validate({ groups: [a, { ...b, serial: 'A' }], pools: [] })).toThrow('已加入');
  expect(() => validate({ groups: [a, b], pools: [pool, { ...pool, name: 'q' }] })).toThrow('引用');
  expect(capacity(tapes)).toBe('容量未知');
});
it('marks dated stale observations as draft-only and blocks undated or incomplete inventory', async () => {
  const time = '2026-12-16T06:00:00Z';
  mock([], false, 'stale', time);
  expect((await readScope(scope, signal)).previewAt).toBe(time);
  for (const status of ['stale', 'incomplete', 'unavailable']) {
    mock([], false, status, status === 'stale' ? undefined : time);
    await expect(candidates(await readScope(scope, signal), '', 'ns', signal)).rejects.toThrow('库存');
  }
});

it('每个副本对应一个独立介质组，副本数限定为 1 至 3 且创建后固定', () => {
  const groups = ['A', 'B', 'C', 'D'].map((name, i) => ({
    name, serial: name, namespace: 'ns',
    tapes: [{ ...storageCells(library)![0], bytes: (i + 1) * 1e12 }],
  }));
  const drafts = (ids: string[]) => ({ groups, pools: [{ name: 'P', groups: ids }] });
  const plans = [1, 2, 3].map(n => drafts(groups.slice(0, n).map(g => g.name)));
  plans.forEach(plan => expect(() => validate(plan)).not.toThrow());
  for (const ids of [[], ['A','A'], ['A','B','C','D'], ['A','']])
    expect(() => validate(drafts(ids))).toThrow();
  expect(() => validate(plans[2], plans[1])).toThrow('副本数');
  expect(() => validate(plans[0], plans[1])).toThrow('副本数');
  expect(poolCapacity(plans[2].pools[0], groups)).toEqual({ raw: '6.00 TB', usable: '1.00 TB' });
});

it('驱动器缺少装载观测和策略时不推断空闲或启用', () => {
  const { drives } = zones({ ...library, inventory: { drives: [{ serial: 'D', address: 1 }] } });
  expect(drives[0].status).toBe('未知');
  expect(drives[0].enabled).toBeUndefined();
});
