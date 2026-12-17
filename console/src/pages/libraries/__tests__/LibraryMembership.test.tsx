import React from 'react';
import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { LibraryProvider } from '@/context/LibraryContext';
import { TaskTrackerProvider } from '@/context/TaskTrackerContext';
import LibrariesPage from '../index';
import type { LibrarySummary } from '@/services/types';

const original = global.fetch;
const lib = {
  membership_revision: '00000000-0000-0000-0000-000000000000',
  library_serial: 'LIB-X',
  namespace: 'ns-x',
  name: '现有带库',
  drive_serials: ['DX'],
};

function reply(items: unknown[], status = 200, next: string | null = null) {
  return {
    ok: status === 200,
    status,
    headers: new Headers({ 'content-type': 'application/json' }),
    text: async () => JSON.stringify({ ...lib, items, next }),
  };
}

function mount(empty = false, fc?: LibrarySummary) {
  const candidate = fc ?? {
    ...lib,
    library_serial: 'DEMO-LIB-C',
    drive_serials: ['DEMO-C01', 'DEMO-C02'],
  };
  let managed: LibrarySummary[] = empty ? [] : [lib];
  const requests = jest.fn(async (url: string, init?: RequestInit) => {
    if (init?.method === 'POST' || init?.method === 'DELETE') {
      const body = JSON.parse(String(init.body));
      const add = init.method === 'POST';
      managed = add ? [{ ...candidate, name: body.name, membership_revision: body.operation }] : [];
      return { ...reply([]), text: async () => JSON.stringify({ ...body, managed: add }) };
    }
    if (url === '/api/admin/libraries') return reply(managed);
    if (url === '/api/admin/libraries?scope=available') return reply([candidate]);
    if (url.includes('DEMO-LIB-C'))
      return { ...reply([]), text: async () => JSON.stringify({ ...candidate, items: [] }) };
    if (url.endsWith('/logical-libraries')) return reply([{ id: 'll', name: '测试逻辑库' }]);
    if (url.includes('/pools?')) return reply([{ id: 'pool', name: '测试磁带池' }]);
    if (url.includes('/tasks?'))
      return reply([{ status: 'running', target: 'T00001L8' }, { status: 'succeeded' }], 200, 'more');
    throw new Error(url);
  });
  global.fetch = requests as unknown as typeof fetch;
  render(
    <LibraryProvider>
      <TaskTrackerProvider>
        <LibrariesPage />
      </TaskTrackerProvider>
    </LibraryProvider>,
  );
  return requests;
}

afterEach(() => {
  global.fetch = original;
  document.querySelector('meta[name="tape-vault-mode"]')?.remove();
});

const modal = () => within(screen.getByRole('dialog'));
async function chooseDevice() {
  fireEvent.click(await modal().findByLabelText('选择 DEMO-LIB-C'));
  fireEvent.click(modal().getByText('下一步'));
  expect(modal().getByText('DEMO-C02')).toBeInTheDocument();
  fireEvent.change(modal().getByLabelText('带库显示名称'), { target: { value: '测试物理库' } });
  fireEvent.click(modal().getByText('下一步'));
  expect(modal().getByText('测试物理库')).toBeInTheDocument();
}
async function openRemove(name: string) {
  const row = screen.getByText(name).closest('tr')!;
  fireEvent.click(within(row).getByText(/更多/));
  fireEvent.click(await screen.findByText('移除管理'));
}

it('adds from the empty state, prevents duplicate registration and removes only the confirmed device (AC17/18)', async () => {
  const requests = mount(true);
  await screen.findByText('暂无已纳管的物理带库');
  const add = screen.getAllByRole('button', { name: '添加物理带库' });
  expect(add).toHaveLength(2);
  fireEvent.click(add[1]);
  expect(modal().getByText('下一步').closest('button')).toBeDisabled();
  await chooseDevice();
  fireEvent.click(modal().getByText('确认添加'));
  await waitFor(() => expect(screen.queryByRole('dialog')).not.toBeInTheDocument());
  await screen.findByText('测试物理库');
  fireEvent.click(screen.getByRole('button', { name: '添加物理带库' }));
  expect(modal().getByLabelText('选择 DEMO-LIB-C')).toBeDisabled();
  fireEvent.click(modal().getByRole('button', { name: /取\s*消/ }));
  await openRemove('测试物理库');
  await modal().findByText('逻辑带库');
  const input = modal().getByLabelText('确认移除的设备序列号');
  const remove = modal().getByRole('button', { name: '确认移除管理' });
  fireEvent.change(input, { target: { value: 'DEMO-LIB-D' } });
  expect(remove).toBeDisabled();
  fireEvent.change(input, { target: { value: 'DEMO-LIB-C' } });
  fireEvent.click(remove);
  await screen.findByText('暂无已纳管的物理带库');
  const writes = requests.mock.calls.filter(([, init]) => init?.method !== 'GET');
  expect(writes.map(([url, init]) => [url, init?.method])).toEqual([
    ['/api/admin/libraries', 'POST'],
    ['/api/admin/libraries/DEMO-LIB-C', 'DELETE'],
  ]);
  expect(JSON.parse(String(writes[1][1]?.body)).membership_revision).toBe(
    JSON.parse(String(writes[0][1]?.body)).operation,
  );
});

it('blocks read-only add and removal', async () => {
  const mode = document.createElement('meta');
  mode.name = 'tape-vault-mode';
  mode.content = 'read-only';
  document.head.appendChild(mode);
  const requests = mount();
  await screen.findByText('现有带库');
  expect(screen.getByRole('button', { name: '添加物理带库' })).toBeDisabled();
  await openRemove('现有带库');
  expect(
    await modal().findByText(/仍有关联逻辑带库.*仍有关联磁带池.*存在未结束的任务.*未全部加载/),
  ).toBeInTheDocument();
  expect(modal().getByText('测试逻辑库')).toBeInTheDocument();
  expect(modal().getByText('测试磁带池')).toBeInTheDocument();
  expect(modal().getByText(/T00001L8/)).toBeInTheDocument();
  expect(modal().getByRole('button', { name: /无法移除/ })).toBeDisabled();
  expect(
    requests.mock.calls.every(([url, init]) => !url.includes('DEMO-') && init?.method === 'GET'),
  ).toBe(true);
});

it('shows the removal check error and lets the user recheck dependencies', async () => {
  const requests = mount();
  await screen.findByText('现有带库');
  requests.mockResolvedValueOnce(reply([], 503));
  await openRemove('现有带库');
  await modal().findByText('无法核对全部依赖，暂不可移除');
  expect(modal().getByRole('button', { name: '确认移除管理' })).toBeDisabled();
  fireEvent.click(modal().getByRole('button', { name: /重\s*试/ }));
  await modal().findByText(/仍有关联磁带池/);
  const poolRequest = requests.mock.calls.find(([url]) => url.includes('/pools?'));
  expect(new Headers(poolRequest?.[1]?.headers).get('x-tapers-logical-library')).toBe('ll');
  expect(modal().getByRole('button', { name: '确认移除管理' })).toBeDisabled();
});

it('keeps the operation ID and target when the response is lost', async () => {
  const requests = mount(true);
  await screen.findByText('暂无已纳管的物理带库');
  fireEvent.click(screen.getAllByRole('button', { name: '添加物理带库' })[0]);
  await chooseDevice();
  requests.mockRejectedValueOnce(new Error('network'));
  fireEvent.click(modal().getByText('确认添加'));
  await modal().findByText(/操作结果尚未确认/);
  expect(modal().getByText('上一步').closest('button')).toBeDisabled();
  requests.mockResolvedValueOnce(reply([], 429));
  fireEvent.click(modal().getByText('重试原请求'));
  await waitFor(() => expect(modal().getByText('重试原请求').closest('button')).not.toHaveClass('ant-btn-loading'));
  expect(modal().getByText('上一步').closest('button')).toBeDisabled();
  fireEvent.click(modal().getByText('重试原请求'));
  await waitFor(() => expect(screen.queryByRole('dialog')).not.toBeInTheDocument());
  const bodies = requests.mock.calls
    .filter(([, init]) => init?.method === 'POST')
    .map(([, init]) => init?.body);
  expect(bodies).toHaveLength(3);
  expect(bodies[1]).toEqual(bodies[0]);
  expect(bodies[2]).toEqual(bodies[0]);
});

it('registers a cached FC identity without inventing a namespace or enabling device actions', async () => {
  const device = { scsi_vendor_id: 'IBM', model: 'TS4300', ports: ['0x5000000000000001'] };
  const requests = mount(true, {
    membership_revision: lib.membership_revision,
    library_serial: 'FC-001',
    registration_pending: true,
    device,
  });
  await screen.findByText('暂无已纳管的物理带库');
  fireEvent.click(screen.getAllByRole('button', { name: '添加物理带库' })[0]);
  fireEvent.click(await modal().findByLabelText('选择 FC-001'));
  fireEvent.click(modal().getByText('下一步'));
  fireEvent.click(modal().getByText('下一步'));
  fireEvent.click(modal().getByText('确认添加'));
  await screen.findByText('已登记 · 待接入');
  const post = requests.mock.calls.find(([, init]) => init?.method === 'POST')![1]!;
  expect(JSON.parse(String(post.body)).device).toEqual(device);
  expect(new Headers(post.headers).has('x-tapers-catalog-namespace')).toBe(false);
  expect(screen.getByRole('button', { name: /重新盘点/ })).toBeDisabled();
  await openRemove('FC-001');
  expect(modal().getByText('尚未接入，无业务资源')).toBeInTheDocument();
  fireEvent.change(modal().getByLabelText('确认移除的设备序列号'), { target: { value: 'FC-001' } });
  fireEvent.click(modal().getByText('确认移除管理'));
  await screen.findByText('暂无已纳管的物理带库');
  expect(requests.mock.calls.every(([url]) => url.startsWith('/api/admin/libraries'))).toBe(true);
});
