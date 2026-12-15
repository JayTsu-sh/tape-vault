import React from 'react';
import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { LibraryProvider } from '@/context/LibraryContext';
import { TaskTrackerProvider } from '@/context/TaskTrackerContext';
import TapesPage from '../index';

function jsonResponse(status: number, body: unknown) {
  const raw = JSON.stringify(body);
  return {
    ok: status >= 200 && status < 300,
    status,
    statusText: `HTTP ${status}`,
    headers: new Headers({ 'content-type': 'application/json' }),
    text: async () => raw,
  };
}

const NS_A = '11111111-1111-4111-8111-111111111111';
const NS_B = '22222222-2222-4222-8222-222222222222';
const POOL_PA = 'aaaa1111-1111-4111-8111-111111111111';
const POOL_PB = 'bbbb2222-2222-4222-8222-222222222222';
const LL_A1 = 'a1a1a1a1-1111-4111-8111-111111111111';
const LL_A2 = 'a2a2a2a2-2222-4222-8222-222222222222';

function renderTapesPage() {
  return render(
    <LibraryProvider>
      <TaskTrackerProvider>
        <TapesPage />
      </TaskTrackerProvider>
    </LibraryProvider>,
  );
}

describe('P05 TapesPage', () => {
  const originalFetch = global.fetch;

  afterEach(() => {
    global.fetch = originalFetch;
    jest.restoreAllMocks();
  });

  it('displays cross-library tapes with same barcode keyed independently and shows partial-failure banner (AC02, AC12)', async () => {
    global.fetch = jest.fn(async (url: string) => {
      if (url === '/api/admin/libraries') {
        return jsonResponse(200, {
          version: 1,
          items: [
            { library_serial: 'LIB-A', name: '库 A', namespace: NS_A },
            { library_serial: 'LIB-B', name: '库 B', namespace: NS_B },
            { library_serial: 'LIB-C', name: '库 C', namespace: '33333333-3333-4333-8333-333333333333' },
          ],
        });
      }
      if (url.startsWith('/api/libraries/LIB-A/admin/tapes')) {
        return jsonResponse(200, {
          library_serial: 'LIB-A',
          namespace: NS_A,
          items: [
            {
              barcode: 'SAME01L8',
              library_serial: 'LIB-A',
              purpose: 'data',
              presence: 'observed',
              location_kind: 'homeslot',
              address: 2,
              online: true,
              available: 8_000_000_000_000,
              pool_id: POOL_PA,
              pool_name: 'PA',
              logical_library_id: LL_A1,
              logical_library_name: 'A1',
              assignment: { pool: POOL_PA, barcode: 'SAME01L8', volume: 'vol-a', revision: 1, online: true },
            },
          ],
          next: null,
        });
      }
      if (url.startsWith('/api/libraries/LIB-B/admin/tapes')) {
        return jsonResponse(200, {
          library_serial: 'LIB-B',
          namespace: NS_B,
          items: [
            {
              barcode: 'SAME01L8',
              library_serial: 'LIB-B',
              purpose: 'data',
              presence: 'observed',
              location_kind: 'homeslot',
              address: 5,
              online: true,
              available: null,
              pool_id: POOL_PB,
              pool_name: 'PB',
              assignment: { pool: POOL_PB, barcode: 'SAME01L8', volume: 'vol-b', revision: 1, online: true },
            },
          ],
          next: null,
        });
      }
      if (url.startsWith('/api/libraries/LIB-C/admin/tapes')) {
        return jsonResponse(503, { error: 'unavailable' });
      }
      return jsonResponse(404, { error: 'not_found' });
    }) as unknown as typeof fetch;

    renderTapesPage();

    await waitFor(() => {
      expect(screen.getAllByText('SAME01L8')).toHaveLength(2);
    });

    // Partial-failure banner for LIB-C while keeping LIB-A & LIB-B
    expect(screen.getByText(/已获取 2\/3 座带库，统计仅含已加载的带库/)).toBeInTheDocument();
    expect(screen.getByText('PA')).toBeInTheDocument();
    expect(screen.getByText('PB')).toBeInTheDocument();
    expect(screen.getByText('8.00 TB')).toBeInTheDocument();
    expect(screen.getByText('仅筛选已加载结果')).toBeInTheDocument();
  });

  it('preserves ownership for not_observed pooled tape and hides all data-tape actions for cleaning tape (AC07)', async () => {
    global.fetch = jest.fn(async (url: string) => {
      if (url === '/api/admin/libraries') {
        return jsonResponse(200, {
          version: 1,
          items: [{ library_serial: 'LIB-A', name: '库 A', namespace: NS_A }],
        });
      }
      if (url.startsWith('/api/libraries/LIB-A/admin/tapes')) {
        return jsonResponse(200, {
          library_serial: 'LIB-A',
          namespace: NS_A,
          items: [
            {
              barcode: 'MISS01L8',
              library_serial: 'LIB-A',
              purpose: 'data',
              presence: 'not_observed',
              location_kind: 'unknown',
              pool_id: POOL_PA,
              pool_name: 'PA',
              logical_library_id: LL_A1,
              logical_library_name: 'A1',
              online: false,
            },
            {
              barcode: 'CLN001L8',
              library_serial: 'LIB-A',
              purpose: 'cleaning',
              cleaning: true,
              presence: 'observed',
              location_kind: 'homeslot',
              address: 9,
            },
          ],
          next: null,
        });
      }
      return jsonResponse(404, { error: 'not_found' });
    }) as unknown as typeof fetch;

    renderTapesPage();

    await waitFor(() => {
      expect(screen.getByText('MISS01L8')).toBeInTheDocument();
      expect(screen.getByText('CLN001L8')).toBeInTheDocument();
    });

    // Pooled not_observed tape retains pool PA and observation hint
    expect(screen.getByText('本次未发现')).toBeInTheDocument();
    expect(screen.getByText('保留原归属')).toBeInTheDocument();
    expect(screen.getByText('PA')).toBeInTheDocument();

    // Cleaning tape row has NO data-tape actions
    const clnRow = screen.getByText('CLN001L8').closest('tr')!;
    expect(within(clnRow).getByText('清洗带')).toBeInTheDocument();
    expect(within(clnRow).getByText('清洗带（无数据带操作）')).toBeInTheDocument();
    expect(within(clnRow).queryByText('初始化并分配')).not.toBeInTheDocument();
    expect(within(clnRow).queryByText('导入已有数据')).not.toBeInTheDocument();
    expect(within(clnRow).queryByText('移至进出口')).not.toBeInTheDocument();
  });

  it('shows distinct confirmations for assign (force_format off by default), import (preserve data), and move to Shared I/E (AC09)', async () => {
    const postCalls: string[] = [];
    global.fetch = jest.fn(async (url: string, init?: RequestInit) => {
      if (init?.method === 'POST') {
        postCalls.push(url);
        return jsonResponse(202, {
          operation: 'op-1',
          library_serial: 'LIB-A',
          namespace: NS_A,
          epoch: 5,
          status: 'queued',
          request: {},
        });
      }
      if (url === '/api/admin/libraries') {
        return jsonResponse(200, {
          version: 1,
          items: [{ library_serial: 'LIB-A', name: '库 A', namespace: NS_A }],
        });
      }
      if (url === '/api/libraries/LIB-A/admin/context') {
        return jsonResponse(200, {
          version: 1,
          library_serial: 'LIB-A',
          namespace: NS_A,
          window: { first_retained: 1, accepting: 5 },
        });
      }
      if (url.startsWith('/api/libraries/LIB-A/admin/pools')) {
        return jsonResponse(200, {
          library_serial: 'LIB-A',
          namespace: NS_A,
          items: [{ id: POOL_PA, name: 'PA' }],
          next: null,
        });
      }
      if (url.startsWith('/api/libraries/LIB-A/admin/tapes')) {
        return jsonResponse(200, {
          library_serial: 'LIB-A',
          namespace: NS_A,
          items: [
            {
              barcode: 'NEW001L8',
              library_serial: 'LIB-A',
              purpose: 'data',
              presence: 'observed',
              location_kind: 'homeslot',
              address: 2,
              pool_id: null,
            },
            {
              barcode: 'POOL01L8',
              library_serial: 'LIB-A',
              purpose: 'data',
              presence: 'observed',
              location_kind: 'homeslot',
              address: 3,
              pool_id: POOL_PA,
              pool_name: 'PA',
              logical_library_id: LL_A1,
              logical_library_name: 'A1',
              assignment: {
                pool: POOL_PA,
                barcode: 'POOL01L8',
                volume: 'vol-01',
                revision: 2,
                online: true,
              },
            },
          ],
          next: null,
        });
      }
      return jsonResponse(404, { error: 'not_found' });
    }) as unknown as typeof fetch;

    const user = userEvent.setup();
    renderTapesPage();

    await waitFor(() => {
      expect(screen.getByText('NEW001L8')).toBeInTheDocument();
    });

    // Side-by-side 初始化并分配 and 导入已有数据
    const newRow = screen.getByText('NEW001L8').closest('tr')!;
    expect(within(newRow).getByRole('button', { name: '初始化并分配' })).toBeInTheDocument();
    expect(within(newRow).getByRole('button', { name: '导入已有数据' })).toBeInTheDocument();

    // Open assign drawer -> force_format checkbox MUST NOT be checked by default
    await user.click(within(newRow).getByRole('button', { name: '初始化并分配' }));
    const forceCheckbox = await screen.findByRole('checkbox', { name: /强制格式化/ });
    expect(forceCheckbox).not.toBeChecked();

    // Proceed to confirmation modal and cancel -> zero POSTs sent
    await user.click(screen.getByRole('button', { name: '下一步：确认初始化并分配' }));
    const confirmAssignBtn = await screen.findByRole('button', { name: '确认初始化并分配' });
    expect(confirmAssignBtn).toBeDisabled();
    const cancelBtns = screen.getAllByRole('button', { name: /取\s*消/ });
    await user.click(cancelBtns[cancelBtns.length - 1]);
    expect(postCalls).toHaveLength(0);

    // Close assign drawer and open import drawer -> explicitly states 保留原数据
    await user.click(screen.getByRole('button', { name: /取\s*消/ }));
    await user.click(within(newRow).getByRole('button', { name: '导入已有数据' }));
    expect(await screen.findByText(/保留原数据，不会格式化介质/)).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: /取\s*消/ }));

    // Open move to Shared I/E on pooled tape -> exact copy & target
    const poolRow = screen.getByText('POOL01L8').closest('tr')!;
    await user.click(within(poolRow).getByRole('button', { name: '移至进出口' }));
    expect(await screen.findByText(/从存储槽 03移至库 A \(LIB-A\)的共享进出口/)).toBeInTheDocument();
    expect(screen.getByText('本库共享进出口')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: '确认移动' })).toBeInTheDocument();
  });

  it('keeps A1 Shared I/E tape ownership under A2 filter and does NOT offer moving it to A2 (AC15)', async () => {
    global.fetch = jest.fn(async (url: string) => {
      if (url === '/api/admin/libraries') {
        return jsonResponse(200, {
          version: 1,
          items: [{ library_serial: 'LIB-A', name: '库 A', namespace: NS_A }],
        });
      }
      if (url === '/api/libraries/LIB-A/admin/context') {
        return jsonResponse(200, {
          version: 1,
          library_serial: 'LIB-A',
          namespace: NS_A,
          window: { first_retained: 1, accepting: 5 },
        });
      }
      if (url === '/api/libraries/LIB-A/admin/logical-libraries') {
        return jsonResponse(200, {
          library_serial: 'LIB-A',
          namespace: NS_A,
          items: [
            { id: LL_A1, name: 'A1', revision: 1 },
            { id: LL_A2, name: 'A2', revision: 1 },
          ],
        });
      }
      if (url.startsWith('/api/libraries/LIB-A/admin/pools')) {
        return jsonResponse(200, {
          library_serial: 'LIB-A',
          namespace: NS_A,
          items: [{ id: POOL_PA, name: 'PA' }],
          next: null,
        });
      }
      if (url.startsWith('/api/libraries/LIB-A/admin/tapes')) {
        return jsonResponse(200, {
          library_serial: 'LIB-A',
          namespace: NS_A,
          items: [
            {
              barcode: 'AA001L8',
              library_serial: 'LIB-A',
              purpose: 'data',
              presence: 'observed',
              location_kind: 'ieslot',
              address: 1,
              pool_id: POOL_PA,
              pool_name: 'PA',
              logical_library_id: LL_A1,
              logical_library_name: 'A1',
              online: true,
            },
          ],
          next: null,
        });
      }
      return jsonResponse(404, { error: 'not_found' });
    }) as unknown as typeof fetch;

    const user = userEvent.setup();
    renderTapesPage();

    await waitFor(() => {
      expect(screen.getByText('AA001L8')).toBeInTheDocument();
    });

    // Switch physical library to LIB-A, then logical library filter to A2
    const libSelect = screen.getByRole('combobox', { name: '按物理带库筛选' });
    await user.click(libSelect);
    const libOptions = await screen.findAllByText('库 A (LIB-A)');
    await user.click(libOptions[libOptions.length - 1]);

    await waitFor(() => {
      expect(screen.getByRole('combobox', { name: '按逻辑带库筛选' })).not.toBeDisabled();
    });

    await user.click(screen.getByRole('combobox', { name: '按逻辑带库筛选' }));
    await user.click(await screen.findByText('A2'));

    // A1 tape in Shared I/E remains visible with original pool PA & A1 ownership, and NO move/assign buttons!
    await waitFor(() => {
      const row = screen.getByText('AA001L8').closest('tr')!;
      expect(within(row).getByText('共享 I/E · 01')).toBeInTheDocument();
      expect(within(row).getByText('PA')).toBeInTheDocument();
      expect(within(row).getByText('归属 A1')).toBeInTheDocument();
      expect(within(row).queryByText('移回归位槽')).not.toBeInTheDocument();
      expect(within(row).queryByText('移至进出口')).not.toBeInTheDocument();
    });
  });
});
