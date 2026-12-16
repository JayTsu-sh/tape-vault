import React from 'react';
import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { PoolCreateWizardDrawer } from '../PoolCreateWizardDrawer';
import { unavailableReason } from '../PoolTapePicker';

const scope = { library_serial: 'LIB', namespace: 'ns' };
const logical = {
  id: 'one',
  name: '分区一',
  revision: 1,
  version: 1,
  resources: { storage_slots: [11, 12], drives: ['D1'] },
};
const tape = {
  barcode: 'T001L8',
  location_kind: 'homeslot',
  address: 11,
  presence: 'observed',
  state: 'unassigned',
  usable: 12000000000000,
};
const request = jest.fn();
const originalFetch = global.fetch;

function reply(body: object, status = 200) {
  return {
    ok: status === 200,
    status,
    headers: new Headers({ 'content-type': 'application/json' }),
    text: async () => JSON.stringify({ ...scope, ...body }),
  };
}

function openWizard(partitioned: boolean) {
  const submit = jest.fn();
  render(
    <PoolCreateWizardDrawer
      open
      libraries={[{ ...scope, logical_partitioning_enabled: partitioned }]}
      initialLibrarySerial="LIB"
      submitting={false}
      submitError={null}
      onClose={jest.fn()}
      onSubmit={submit}
      getNamespaceForLibrary={async () => scope.namespace}
    />,
  );
  fireEvent.change(screen.getByLabelText('磁带池名称'), { target: { value: 'pool' } });
  return submit;
}
const next = () => screen.getByRole('button', { name: '下一步' });
const clickNext = async () => {
  await waitFor(() => expect(next()).toBeEnabled());
  fireEvent.click(next());
};

beforeEach(() => {
  global.fetch = request.mockReset();
});
afterEach(() => {
  global.fetch = originalFetch;
});

it('keeps the selected logical library on every page and precheck, blocks incomplete replies and submits only verified barcodes', async () => {
  const second = { ...tape, barcode: 'T002L8', address: 12, usable: null };
  const preview = {
    name: 'pool',
    file_limit: 1000000,
    status: 'eligible',
    name_available: true,
    logical_library: logical.id,
  };
  request
    .mockResolvedValueOnce(reply({ items: [logical] }))
    .mockResolvedValueOnce(
      reply({ items: [tape, { ...tape, barcode: 'IE01L8', location_kind: 'ieslot' }], next: 'cursor' }),
    )
    .mockResolvedValueOnce(
      reply({ items: [second, { ...tape, barcode: 'OUTL8', address: 13 }], next: null }),
    )
    .mockResolvedValueOnce(reply({ ...preview, tapes: [] }))
    .mockResolvedValueOnce(
      reply({
        ...preview,
        tapes: [tape, second].map(({ barcode }) => ({ barcode, status: 'eligible' })),
      }),
    );
  const submit = openWizard(true);
  await clickNext();
  fireEvent.click(await screen.findByLabelText('选择磁带 T001L8'));
  expect(screen.queryByText('IE01L8')).not.toBeInTheDocument();
  fireEvent.click(screen.getByLabelText('仅显示可分配'));
  expect(screen.getByLabelText('选择磁带 IE01L8')).toBeDisabled();
  expect(screen.getByLabelText('选择磁带 OUTL8')).toBeDisabled();
  fireEvent.change(screen.getByLabelText('搜索磁带条码'), { target: { value: '002,unknown' } });
  fireEvent.click(screen.getByLabelText('选择磁带 T002L8'));
  expect(screen.getByText(/已选 2/)).toBeInTheDocument();
  expect(screen.getByText(/12.00 TB/)).toHaveTextContent('1 盘');
  await clickNext();
  await screen.findByText('预检请求失败');
  expect(next()).toBeDisabled();
  fireEvent.click(screen.getByText('重新预检'));
  await screen.findByText('全部可纳入');
  expect(request.mock.calls[2][0]).toContain('after=cursor');
  for (const [, init] of request.mock.calls.slice(1))
    expect(init.headers['x-tapers-logical-library']).toBe(logical.id);
  expect(JSON.parse(request.mock.calls[3][1].body).tapes).toEqual(['T001L8', 'T002L8']);
  await clickNext();
  fireEvent.click(screen.getByText('确认提交选带建池'));
  expect(submit).toHaveBeenCalledWith(
    expect.objectContaining({
      logicalLibrary: logical.id,
      payload: expect.objectContaining({ tapes: ['T001L8', 'T002L8'], confirm_format: false }),
    }),
  );
});

it('does not fall back to physical inventory when a partitioned library fails or has no options', async () => {
  request
    .mockResolvedValueOnce(reply({}, 503))
    .mockResolvedValueOnce(reply({ items: [] }))
    .mockResolvedValueOnce(reply({ items: [logical, { ...logical, id: 'two', name: '分区二' }] }));
  openWizard(true);
  await screen.findByText('无法确认带库范围');
  expect(next()).toBeDisabled();
  fireEvent.click(screen.getByRole('button', { name: /重\s*试/ }));
  await screen.findByText(/请先创建逻辑带库/);
  expect(next()).toBeDisabled();
  fireEvent.click(screen.getByRole('button', { name: /刷\s*新/ }));
  await screen.findByRole('combobox', { name: '选择所属逻辑带库' });
  expect(next()).toBeDisabled();
  expect(request.mock.calls.map(([url]) => url)).toEqual(
    Array(3).fill('/api/libraries/LIB/admin/logical-libraries'),
  );
});

it('uses physical inventory directly, prevents stale selection on refresh and requires explicit empty pool choice', async () => {
  request
    .mockResolvedValueOnce(reply({ items: [tape] }))
    .mockResolvedValueOnce(reply({ inventory_available: false, items: [tape] }));
  const submit = openWizard(false);
  await clickNext();
  fireEvent.click(await screen.findByLabelText('选择磁带 T001L8'));
  expect(request.mock.calls[0][0]).toContain('/admin/tapes?');
  expect(request.mock.calls[0][1].headers['x-tapers-logical-library']).toBeUndefined();
  expect(next()).toBeEnabled();
  fireEvent.click(screen.getByText('刷新库存'));
  await screen.findByText('库存查询失败');
  expect(next()).toBeDisabled();
  fireEvent.click(screen.getByLabelText(/创建空磁带池/));
  await clickNext();
  await clickNext();
  fireEvent.click(screen.getByText('确认创建空池'));
  expect(submit).toHaveBeenCalledWith(
    expect.objectContaining({
      logicalLibrary: undefined,
      payload: expect.objectContaining({ tapes: [], confirm_format: false }),
    }),
  );
  expect(request).toHaveBeenCalledTimes(2);
});

it('rejects unavailable or incompatible tapes even if the inventory endpoint returns them', () => {
  for (const fields of [
    { cleaning: true },
    { blacklisted: true },
    { presence: 'not_observed' },
    { pool_id: 'p' },
    { task_id: 't' },
    { barcode: 'T003L9' },
    { logical_library_id: 'two' },
    { location_kind: 'drive' },
  ]) {
    expect(unavailableReason({ ...tape, ...fields }, 'L8', logical)).toBeTruthy();
  }
  expect(unavailableReason(tape, 'L8', logical)).toBeNull();
});

it('requires both the drive and the original storage slot in the logical library', () => {
  const loaded = { ...tape, location_kind: 'drive', address: 300, location: { source_address: 11 } };
  expect(unavailableReason(loaded, 'none', logical, new Map([[300, 'D1']]))).toBeNull();
  expect(unavailableReason(loaded, 'none', logical, new Map([[300, 'D2']]))).toBeTruthy();
  expect(
    unavailableReason(
      { ...loaded, location: { source_address: 18 } },
      'none',
      logical,
      new Map([[300, 'D1']]),
    ),
  ).toBeTruthy();
});
