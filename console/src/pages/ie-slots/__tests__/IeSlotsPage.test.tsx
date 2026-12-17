import React from 'react';
import { fireEvent, render, screen, within } from '@testing-library/react';
import { LibraryProvider } from '@/context/LibraryContext';
import { TaskTrackerProvider } from '@/context/TaskTrackerContext';
import IeSlotsPage from '../index';
import { loadIeInventory, moveBlock, prepareReturn } from '../inventory';

const original = global.fetch;
const scope = { library_serial: 'LIB-A', namespace: 'ns-a' };
const signal = new AbortController().signal;

function setup(cleaning = false) {
  const barcode = cleaning ? 'CLNU01L8' : 'A00001L8';
  const tape: Record<string, unknown> = {
    ...scope,
    barcode,
    location_kind: 'ieslot',
    address: 101,
    cleaning,
    presence: 'observed',
  };
  const library = {
    ...scope,
    inventory_owner_current: true,
    num_of_ieslots: 5,
    inventory: {
      slot_layout: { ie_start: 101 },
      volumes: [{ address: 101, barcode, element_type: 3, medium_type: cleaning ? 2 : 1 }],
    },
  };
  let inventoryStatus = "current";
  const requests = jest.fn(async (url: string, init?: RequestInit) => {
    function reply(data: object) {
      return {
        ok: true,
        status: 200,
        headers: new Headers({ 'content-type': 'application/json' }),
        text: async () => JSON.stringify({ ...scope, ...data }),
      };
    }
    if (init?.method && init.method !== 'GET') throw new TypeError('Failed to fetch');
    if (url === '/api/admin/libraries') return reply({ items: [scope], next: null });
    if (url.endsWith('/admin/library')) return reply({ library });
    if (url.endsWith('/admin/context')) return reply({ window: { accepting: 7, first_retained: 1 } });
    if (url.endsWith('/admin/tapes/' + barcode)) return reply({ tape });
    if (url.endsWith('/logical-libraries')) return reply({ inventory: { status: inventoryStatus }, items: [{ id: 'L1', name: '逻辑库一' }] });
    if (url.includes('/tasks?')) return reply({ items: [], next: null });
    throw new Error(url);
  });
  global.fetch = requests as unknown as typeof fetch;
  return { library, tape, requests, setInventoryStatus: (status: string) => { inventoryStatus = status; } };
}
afterEach(() => {
  global.fetch = original;
  localStorage.clear();
});

it('shows physical I/E slots once, filters by barcode and explains cleaning media in detail', async () => {
  const { requests } = setup(true);
  render(
    <LibraryProvider>
      <TaskTrackerProvider>
        <IeSlotsPage />
      </TaskTrackerProvider>
    </LibraryProvider>,
  );
  expect(await screen.findByText('IE-05')).toBeInTheDocument();
  expect(screen.getAllByText('空闲')).toHaveLength(4);
  expect(screen.getByRole('button', { name: '移入库内' })).toBeDisabled();
  fireEvent.change(screen.getByLabelText('搜索运维槽位'), { target: { value: 'clnu' } });
  expect(screen.queryByText('IE-02')).toBeNull();
  fireEvent.click(screen.getByText('CLNU01L8'));
  const drawer = within(await screen.findByRole('dialog'));
  expect(drawer.getByText('清洗带不支持移入库内')).toBeInTheDocument();
  expect(await drawer.findByText('已查询的记录中暂无关联任务')).toBeInTheDocument();
  expect(requests.mock.calls.filter(([url]) => url.includes('/tapes/'))).toHaveLength(1);
  expect(requests.mock.calls.some(([, init]) => init?.method === 'POST')).toBe(false);
});

it('requires a target for unassigned data and rechecks its physical position before return', async () => {
  const { tape } = setup();
  const [row] = (await loadIeInventory(scope, signal)).rows;
  await expect(prepareReturn(row, undefined, signal)).rejects.toThrow('请选择目标逻辑带库');
  expect(await prepareReturn(row, 'L1', signal)).toMatchObject({
    path: '/libraries/LIB-A/admin/tapes/A00001L8/move',
    logicalLibrary: 'L1',
    epoch: 7,
    body: { change: { barcode: 'A00001L8', destination: 'homeslot', pool: null } },
  });
  tape.address = 102;
  await expect(prepareReturn(row, 'L1', signal)).rejects.toThrow('磁带位置或身份已变化');
});

it('keeps the original pool and rejects an intervening assignment revision', async () => {
  const { tape } = setup();
  const assignment = { barcode: tape.barcode, pool: 'P1', revision: 3, volume: 'vol-1' };
  Object.assign(tape, { logical_library_id: 'L1', assignment });
  const [row] = (await loadIeInventory(scope, signal)).rows;
  expect(await prepareReturn(row, undefined, signal)).toMatchObject({
    path: '/libraries/LIB-A/admin/pools/P1/tapes/A00001L8/move',
    logicalLibrary: 'L1',
    body: { change: { destination: 'homeslot', pool: 'P1', volume: 'vol-1', revision: 3 } },
  });
  assignment.revision++;
  await expect(prepareReturn(row, undefined, signal)).rejects.toThrow('磁带状态或归属已变化');
});

it('prevents movement on stale inventory and mismatched library identity', async () => {
  const { tape, library } = setup();
  library.inventory_owner_current = false;
  expect(moveBlock((await loadIeInventory(scope, signal)).rows[0])).toContain('库存已过期');
  library.inventory_owner_current = true;
  tape.library_serial = 'LIB-B';
  expect(moveBlock((await loadIeInventory(scope, signal)).rows[0])).toContain('身份已变化');
});

it('waits for confirmation and blocks repeat movement after a lost response', async () => {
  const { requests, tape } = setup();
  tape.logical_library_id = 'L1';
  render(
    <LibraryProvider>
      <TaskTrackerProvider>
        <IeSlotsPage />
      </TaskTrackerProvider>
    </LibraryProvider>,
  );
  const writes = () => requests.mock.calls.filter(([, init]) => init?.method === 'POST');
  fireEvent.click(await screen.findByRole('button', { name: '移入库内' }));
  const modal = within(await screen.findByRole('dialog'));
  expect(writes()).toHaveLength(0);
  fireEvent.click(modal.getByRole('button', { name: '确认移动' }));
  expect(await screen.findByText(/磁带 A00001L8 的移动结果待确认/)).toBeInTheDocument();
  expect(writes()).toHaveLength(1);
  const [path, request] = writes()[0];
  expect(path).toBe('/api/libraries/LIB-A/admin/tapes/A00001L8/move');
  expect(JSON.parse(String(request?.body))).toMatchObject({
    change: { barcode: 'A00001L8', destination: 'homeslot', logical_library: 'L1' },
  });
  expect(screen.getByRole('button', { name: '移入库内' })).toBeDisabled();
});

it.each(['stale', 'incomplete', 'unavailable', 'unknown'])('确认归位时拒绝已变为 %s 的库存', async (status) => {
  const { setInventoryStatus } = setup();
  const [row] = (await loadIeInventory(scope, signal)).rows;
  setInventoryStatus(status);
  await expect(prepareReturn(row, 'L1', signal)).rejects.toThrow('库存已过期');
  expect(moveBlock((await loadIeInventory(scope, signal)).rows[0])).toContain('库存已过期');
});

it('归位确认时检测最新槽位已经换带', async () => {
  const { library } = setup();
  const [row] = (await loadIeInventory(scope, signal)).rows;
  const slot = library.inventory.volumes[0];
  slot.barcode = 'CHANGEDL8';
  await expect(prepareReturn(row, 'L1', signal)).rejects.toThrow('磁带已变化');
});
