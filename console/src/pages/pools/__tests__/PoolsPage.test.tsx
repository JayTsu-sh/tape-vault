import React from 'react';
import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { LibraryProvider } from '@/context/LibraryContext';
import { TaskTrackerProvider } from '@/context/TaskTrackerContext';
import PoolsPage from '../index';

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
const POOL_EMPTY = 'eeee1111-1111-4111-8111-111111111111';
const REP_ID = '99999999-9999-4999-8999-999999999999';
const CREATE_UUID = '77777777-7777-4777-8777-777777777777';

const DEFAULT_POLICY = {
  media_restriction: 'none',
  mount_limit: 0,
  low_space_warning_enabled: true,
  low_space_warning_threshold: 0,
  no_space_warning_enabled: true,
};

function renderPoolsPage() {
  return render(
    <LibraryProvider>
      <TaskTrackerProvider>
        <PoolsPage />
      </TaskTrackerProvider>
    </LibraryProvider>,
  );
}

describe('P06 PoolsPage', () => {
  const originalFetch = global.fetch;

  beforeEach(() => {
    window.sessionStorage.clear();
  });

  afterEach(() => {
    global.fetch = originalFetch;
    jest.restoreAllMocks();
  });

  it('displays 2/3 capacity coverage, 20.00 TB total, and supports Replicated Pools lookup by ID without double-counting (AC08)', async () => {
    global.fetch = jest.fn(async (url: string) => {
      if (url === '/api/admin/libraries') {
        return jsonResponse(200, {
          version: 1,
          items: [
            { library_serial: 'LIB-A', name: '库 A', namespace: NS_A },
            { library_serial: 'LIB-B', name: '库 B', namespace: NS_B, logical_partitioning_enabled: false },
          ],
        });
      }
      if (url.startsWith('/api/libraries/LIB-A/admin/pools?')) {
        return jsonResponse(200, {
          library_serial: 'LIB-A',
          namespace: NS_A,
          items: [
            {
              id: POOL_PA,
              library_serial: 'LIB-A',
              name: 'PA',
              file_limit: 1000000,
              revision: 1,
              created_at_millis: 1700000000000,
              policy: DEFAULT_POLICY,
            },
          ],
          next: null,
        });
      }
      if (url.startsWith('/api/libraries/LIB-B/admin/pools?')) {
        return jsonResponse(200, {
          library_serial: 'LIB-B',
          namespace: NS_B,
          items: [],
          next: null,
        });
      }
      if (url.startsWith(`/api/libraries/LIB-A/admin/pools/${POOL_PA}/tapes`)) {
        return jsonResponse(200, {
          library_serial: 'LIB-A',
          namespace: NS_A,
          pool: POOL_PA,
          items: [
            { barcode: 'T1', usable: 10_000_000_000_000, used: 2_000_000_000_000, available: 8_000_000_000_000 },
            { barcode: 'T2', usable: 10_000_000_000_000, used: 3_000_000_000_000, available: 7_000_000_000_000 },
            { barcode: 'T3', usable: null, used: null, available: null },
          ],
          next: null,
        });
      }
      if (url === `/api/admin/replicated-pools/${REP_ID}`) {
        return jsonResponse(200, {
          replicated_pool: {
            id: REP_ID,
            name: 'R',
            status: 'succeeded',
            conflict_summary: null,
            members: [
              { pool_id: POOL_PA, pool_name: 'PA', library_serial: 'LIB-A', status: 'ok' },
              { pool_id: 'pool-pb', pool_name: 'PB', library_serial: 'LIB-B', status: 'ok' },
            ],
          },
        });
      }
      return jsonResponse(404, { error: 'not_found' });
    }) as unknown as typeof fetch;

    const user = userEvent.setup();
    renderPoolsPage();

    // Standard pool row shows 2/3 coverage and 20.00 TB total
    await waitFor(() => {
      expect(screen.getByText('PA')).toBeInTheDocument();
      expect(screen.getByText('2/3')).toBeInTheDocument();
    });
    expect(screen.getByText(/20\.00 TB/)).toBeInTheDocument();

    // Delete button is disabled because PA has 3 member tapes
    const paRow = screen.getByText('PA').closest('tr')!;
    expect(within(paRow).getByRole('button', { name: /删\s*除/ })).toBeDisabled();

    // Switch to 2nd tab: 多副本池
    await user.click(screen.getByRole('tab', { name: '多副本池' }));
    expect(screen.getByText(/多副本池（按 ID 查询）/)).toBeInTheDocument();
    expect(screen.getByText(/不重复计算物理容量/)).toBeInTheDocument();

    // Look up replicated pool R by UUID
    await user.type(screen.getByLabelText('按 ID 查询多副本池'), REP_ID);
    await user.click(screen.getByRole('button', { name: /按 ID 查询/ }));

    await waitFor(() => {
      expect(screen.getByText('R')).toBeInTheDocument();
      expect(screen.getByText('2 个底层池')).toBeInTheDocument();
    });
    expect(screen.getByText('PB')).toBeInTheDocument();
  });

  it('runs 4-step creation wizard with blocked precheck reason, non-preselected format auth, and UUID status lookup without duplicate POST (AC10)', async () => {
    const postCreateCalls: string[] = [];

    global.fetch = jest.fn(async (url: string, init?: RequestInit) => {
      if (url === '/api/admin/libraries') {
        return jsonResponse(200, {
          version: 1,
          items: [{ library_serial: 'LIB-A', name: '库 A', namespace: NS_A }],
        });
      }
      if (url === '/api/libraries/LIB-A/admin/logical-libraries') {
        return jsonResponse(200, { library_serial: 'LIB-A', namespace: NS_A, items: [] });
      }
      if (url.startsWith('/api/libraries/LIB-A/admin/pools?') && (!init?.method || init.method === 'GET')) {
        return jsonResponse(200, {
          library_serial: 'LIB-A',
          namespace: NS_A,
          items: [
            {
              id: POOL_EMPTY,
              library_serial: 'LIB-A',
              name: 'empty-pool',
              file_limit: 1000000,
              revision: 1,
              created_at_millis: 1700000000000,
              policy: DEFAULT_POLICY,
            },
          ],
          next: null,
        });
      }
      if (url.startsWith(`/api/libraries/LIB-A/admin/pools/${POOL_EMPTY}/tapes`)) {
        return jsonResponse(200, {
          library_serial: 'LIB-A',
          namespace: NS_A,
          pool: POOL_EMPTY,
          items: [],
          next: null,
        });
      }
      if (url.startsWith('/api/libraries/LIB-A/admin/tapes?')) {
        return jsonResponse(200, {
          library_serial: 'LIB-A',
          namespace: NS_A,
          items: ['T00001L8', 'T00002L8'].map((barcode, address) => ({
            barcode, address, location_kind: 'homeslot', presence: 'observed',
          })),
          next: null,
        });
      }
      if (url === '/api/libraries/LIB-A/admin/pool-create/preview') {
        return jsonResponse(200, {
          version: 1,
          library_serial: 'LIB-A',
          namespace: NS_A,
          status: 'blocked',
          name: 'new-pool',
          name_available: true,
          file_limit: 1000000,
          tapes: [
            { barcode: 'T00001L8', status: 'eligible' },
            { barcode: 'T00002L8', status: 'blocked', detail: '该磁带已归属其他磁带池' },
          ],
        });
      }
      if (url === '/api/libraries/LIB-A/admin/pools' && init?.method === 'POST') {
        postCreateCalls.push(url);
        return jsonResponse(202, {
          id: CREATE_UUID,
          name: 'new-pool',
          status: 'running',
          library_serial: 'LIB-A',
          namespace: NS_A,
          tapes: [],
          pool: null,
        });
      }
      if (url === `/api/libraries/LIB-A/admin/pool-create/${CREATE_UUID}`) {
        return jsonResponse(200, {
          version: 1,
          library_serial: 'LIB-A',
          namespace: NS_A,
          id: CREATE_UUID,
          name: 'new-pool',
          file_limit: 1000000,
          status: 'running',
          confirm_format: false,
          tapes: [{ barcode: 'T00001L8', status: 'running' }],
          pool: null,
        });
      }
      return jsonResponse(404, { error: 'not_found' });
    }) as unknown as typeof fetch;

    const user = userEvent.setup();
    renderPoolsPage();

    await waitFor(() => {
      expect(screen.getByText('empty-pool')).toBeInTheDocument();
    });

    // Open Edit drawer and verify change diff preview
    const emptyRow = screen.getByText('empty-pool').closest('tr')!;
    await user.click(within(emptyRow).getByRole('button', { name: /编\s*辑/ }));
    const editNameInput = await screen.findByLabelText('编辑磁带池名称');
    await user.clear(editNameInput);
    await user.type(editNameInput, 'empty-pool-renamed');
    expect(screen.getByText('变更差异预览')).toBeInTheDocument();
    expect(screen.getByText('empty-pool-renamed')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: /取\s*消/ }));

    await user.click(screen.getByRole('button', { name: /创建磁带池/ }));
    await user.type(screen.getByLabelText('磁带池名称'), 'new-pool');
    await user.click(screen.getByRole('button', { name: '下一步' }));
    await user.click(await screen.findByLabelText('选择磁带 T00001L8'));
    await user.click(screen.getByLabelText('选择磁带 T00002L8'));
    await user.click(screen.getByRole('button', { name: '下一步' }));

    await waitFor(() => {
      expect(screen.getByText('T00002L8')).toBeInTheDocument();
      expect(screen.getByText('该磁带已归属其他磁带池')).toBeInTheDocument();
    });
    const formatCheckbox = screen.getByRole('checkbox', { name: /授权初始化空介质/ });
    expect(formatCheckbox).not.toBeChecked();
    expect(screen.getByText(/保留已有卷/)).toBeInTheDocument();
    // Next button blocked because precheck returned blocked
    expect(screen.getByRole('button', { name: '下一步' })).toBeDisabled();

    await user.click(screen.getByText('移除被拒磁带并返回选带'));
    expect(await screen.findByLabelText('选择磁带 T00001L8')).toBeChecked();
    expect(screen.getByLabelText('选择磁带 T00002L8')).not.toBeChecked();

    // Close wizard and verify UUID progress lookup does NOT trigger a 2nd POST create
    await user.click(screen.getByRole('button', { name: /取\s*消/ }));
    await user.click(screen.getByRole('button', { name: /按建池 UUID 查询进度/ }));
    await user.type(screen.getByLabelText('输入建池 UUID'), CREATE_UUID);
    await user.click(screen.getByRole('button', { name: '查询进度' }));

    await waitFor(() => {
      expect(screen.getByText(/选带建池进度追踪：new-pool/)).toBeInTheDocument();
    });
    expect(postCreateCalls).toHaveLength(0);
  }, 15000);
});
