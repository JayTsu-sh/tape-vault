import React from 'react';
import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { LibraryProvider, useLibraryContext } from '@/context/LibraryContext';
import OverviewPage from '../index';

function ScopeButtons() {
  const { selectLibrary } = useLibraryContext();
  return (
    <>
      <button onClick={() => selectLibrary('LIB-A')}>库 A</button>
      <button onClick={() => selectLibrary('LIB-B')}>库 B</button>
    </>
  );
}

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
const TB = 1_000_000_000_000;

describe('OverviewPage (P01 首页概览)', () => {
  const originalFetch = global.fetch;

  afterEach(() => {
    global.fetch = originalFetch;
    jest.restoreAllMocks();
  });

  it(
    'renders 6 clickable metric cards, capacity coverage (AC08), tape allocation, deduplicated shared I/E (AC13), and no internal topology text (AC01)',
    async () => {
      const navigated: string[] = [];
      const fetchMock = jest.fn(async (url: string, init?: RequestInit) => {
        if (url === '/api/admin/libraries') {
          return jsonResponse(200, {
            version: 1,
            items: [
              {
                library_serial: 'LIB-A',
                name: '库 A',
                namespace: NS_A,
                inventory_state: 'current',
                inventory_collected_at: '2026-12-15T08:00:00Z',
                logical_partitioning_enabled: true,
                logical_library_count: 2,
                num_of_drives: 2,
                num_of_slots: 4,
                num_of_ieslots: 2,
                num_of_volumes: 4,
                storage_slots: [
                  { address: 1001, display_index: 1, status: 'data', barcode: 'AA001L8' },
                  { address: 1002, display_index: 2, status: 'data', barcode: 'AA002L8' },
                  { address: 1003, display_index: 3, status: 'empty' },
                  { address: 1004, display_index: 4, status: 'cleaning', barcode: 'CLN001' },
                ],
                shared_ie_slots: [
                  { address: 16, display_index: 1, status: 'data', barcode: 'AA003L8' },
                  { address: 17, display_index: 2, status: 'empty' },
                ],
              },
            ],
          });
        }
        if (url === '/api/libraries/LIB-A/admin/library') {
          return jsonResponse(200, {
            version: 1,
            library_serial: 'LIB-A',
            namespace: NS_A,
            library: {
              library_serial: 'LIB-A',
              name: '库 A',
              inventory_state: 'current',
              inventory_collected_at: '2026-12-15T08:00:00Z',
              num_of_drives: 2,
              num_of_slots: 4,
              num_of_ieslots: 2,
              storage_slots: [
                { address: 1001, display_index: 1, status: 'data', barcode: 'AA001L8' },
                { address: 1002, display_index: 2, status: 'data', barcode: 'AA002L8' },
                { address: 1003, display_index: 3, status: 'empty' },
                { address: 1004, display_index: 4, status: 'cleaning', barcode: 'CLN001' },
              ],
              shared_ie_slots: [
                { address: 16, display_index: 1, status: 'data', barcode: 'AA003L8' },
                { address: 17, display_index: 2, status: 'empty' },
              ],
            },
          });
        }
        if (url === '/api/libraries/LIB-A/admin/logical-libraries') {
          return jsonResponse(200, {
            version: 1,
            library_serial: 'LIB-A',
            namespace: NS_A,
            items: [
              {
                version: 1,
                id: 'll-a1',
                name: 'A1',
                revision: 1,
                resources: { drives: ['D1'], storage_slots: [1001, 1002], ie_slots: [] },
              },
              {
                version: 1,
                id: 'll-a2',
                name: 'A2',
                revision: 1,
                resources: { drives: ['D2'], storage_slots: [1003, 1004], ie_slots: [] },
              },
            ],
          });
        }
        if (url === '/api/libraries/LIB-A/admin/drives') {
          return jsonResponse(200, {
            library_serial: 'LIB-A',
            namespace: NS_A,
            items: [
              { serial: 'D1', state: 'ready', volume: '11111111-2222-4333-8444-555555555555' },
              { serial: 'D2', mount_state: 'empty' },
            ],
          });
        }
        if (url.startsWith('/api/libraries/LIB-A/admin/tapes')) {
          return jsonResponse(200, {
            library_serial: 'LIB-A',
            namespace: NS_A,
            items: [
              // 2 data tapes with 10 TB each (5 TB used each -> 50% utilization)
              {
                barcode: 'AA001L8',
                purpose: 'data',
                presence: 'observed',
                pool_id: 'pool-pa',
                pool_name: 'PA',
                usable: 10 * TB,
                used: 5 * TB,
              },
              {
                barcode: 'AA002L8',
                purpose: 'data',
                presence: 'observed',
                pool_id: 'pool-pa',
                pool_name: 'PA',
                usable: 10 * TB,
                used: 5 * TB,
              },
              // 1 data tape with unknown capacity (must NOT infer from LTO-8)
              {
                barcode: 'AA003L8',
                purpose: 'data',
                presence: 'observed',
                media_type: 'LTO-8',
                usable: null,
                used: null,
              },
              // 1 cleaning tape (excluded from capacity, listed separately)
              {
                barcode: 'CLN001',
                purpose: 'cleaning',
                cleaning: true,
                presence: 'observed',
                usable: 1 * TB,
                used: 0,
              },
              // 1 pooled but not_observed tape (NOT counted in in-library inventory)
              {
                barcode: 'AA999L8',
                purpose: 'data',
                presence: 'not_observed',
                pool_id: 'pool-pa',
                pool_name: 'PA',
                usable: 10 * TB,
                used: 2 * TB,
              },
            ],
            next: null,
          });
        }
        if (url.startsWith('/api/libraries/LIB-A/admin/pools')) {
          const scope = new Headers(init?.headers).get('x-tapers-logical-library');
          if (scope === 'll-a2') return jsonResponse(200, { library_serial: 'LIB-A', namespace: NS_A, items: [] });
          return jsonResponse(200, {
            library_serial: 'LIB-A',
            namespace: NS_A,
            items: [
              {
                id: 'pool-pa',
                library_serial: 'LIB-A',
                name: 'PA',
                file_limit: 0,
                revision: 1,
                created_at_millis: 1700000000000,
                policy: {
                  media_restriction: 'none',
                  mount_limit: 0,
                  low_space_warning_enabled: true,
                  low_space_warning_threshold: 0,
                  no_space_warning_enabled: true,
                },
              },
            ],
            next: null,
          });
        }
        if (url.startsWith('/api/libraries/LIB-A/admin/tasks')) {
          return jsonResponse(200, {
            library_serial: 'LIB-A',
            namespace: NS_A,
            items: [
              {
                version: 1,
                library_serial: 'LIB-A',
                namespace: NS_A,
                operation: 'op-running-1',
                epoch: 1,
                request: {
                  version: 1,
                  library: 'LIB-A',
                  namespace: NS_A,
                  epoch: 1,
                  operation: 'op-running-1',
                  change: { kind: 'library-rescan' },
                },
                fingerprint: 'a'.repeat(64),
                status: 'running',
                created_at_millis: 1700000005000,
                completed_at_millis: null,
                owner_epoch: 1,
                result: null,
              },
            ],
            next: null,
          });
        }
        throw new Error(`Unexpected fetch: ${url}`);
      });
      global.fetch = fetchMock as unknown as typeof fetch;

      const user = userEvent.setup();
      render(
        <LibraryProvider onNavigate={(p) => navigated.push(p)}>
          <OverviewPage />
        </LibraryProvider>,
      );

      // AC08: Capacity = 20.00 TB, coverage 2/3, 50.0% utilization, cleaning excluded
      await waitFor(() => {
        expect(screen.getByText('20.00 TB')).toBeInTheDocument();
      });
      expect(screen.getByText('已采集 2/3 盘')).toBeInTheDocument();
      expect(screen.getByText('50.0%')).toBeInTheDocument();
      expect(screen.getByText('剩余')).toBeInTheDocument();
      expect(screen.getAllByText('10.00 TB')).toHaveLength(2);
      expect(screen.getByText('已装带').nextElementSibling).toHaveTextContent('1');
      expect(screen.getByText('未装带').nextElementSibling).toHaveTextContent('1');
      expect(screen.queryByRole('combobox')).not.toBeInTheDocument();

      // In-library inventory tapes = 4 (3 observed data + 1 cleaning; excludes not_observed AA999L8)
      expect(within(screen.getByTestId('metric-card-tapes')).getByText('4')).toBeInTheDocument();
      expect(
        within(screen.getByTestId('metric-card-logical-libraries')).getByText('2'),
      ).toBeInTheDocument();
      expect(within(screen.getByTestId('metric-card-storage-pools')).getByText('0')).toBeInTheDocument();
      expect(within(screen.getByTestId('metric-card-tasks')).getByText('1')).toBeInTheDocument();

      const poolCalls = fetchMock.mock.calls.filter(([url]) => url.includes('/admin/pools?'));
      expect(poolCalls.map(([, init]) => new Headers(init?.headers).get('x-tapers-logical-library')))
        .toEqual(expect.arrayContaining(['ll-a1', 'll-a2']));

      // Tape allocation note mentions 1 pooled-but-not_observed tape separately
      expect(screen.getByText(/另有 1 盘已分池磁带本次未发现/)).toBeInTheDocument();

      // AC13: Shared I/E deduplicated per physical library = 1/2 (NOT 2/4 across A1 & A2)
      expect(screen.getByTestId('shared-ie-slot-summary')).toHaveTextContent('已占用 1 / 共 2');
      expect(screen.getByTestId('storage-slot-summary')).toHaveTextContent('已占用 3 / 共 4');

      // Clickable metric cards navigate with scope
      await user.click(screen.getByTestId('metric-card-storage-pools'));
      expect(navigated).toContain('/storage-pools');
      await user.click(screen.getByTestId('metric-card-tasks'));
      expect(navigated).toContain('/tasks?status=running');
      await user.click(screen.getByTestId('metric-card-tapes'));
      expect(navigated).toContain('/tapes?presence=observed');
      await user.click(screen.getByText(/另有 1 盘已分池磁带本次未发现/));
      expect(navigated).toContain('/tapes?presence=not_observed');

      // AC01: Never leak internal topology jargon
      const bodyText = document.body.textContent ?? '';
      expect(bodyText).not.toMatch(/Leader|VIP|FDB|FoundationDB|owner_epoch|集群|节点/i);
    },
    20000,
  );

  it(
    'distinguishes uncollected library (未采集) from confirmed empty library (0) and refresh never triggers rescan (AC03)',
    async () => {
      const fetchCalls: Array<{ url: string; method: string }> = [];
      const fetchMock = jest.fn(async (url: string, init?: RequestInit) => {
        fetchCalls.push({ url, method: init?.method ?? 'GET' });
        if (url === '/api/admin/libraries') {
          return jsonResponse(200, {
            version: 1,
            items: [
              {
                library_serial: 'LIB-A',
                name: '库 A',
                namespace: NS_A,
                inventory_state: 'uncollected',
              },
              {
                library_serial: 'LIB-B',
                name: '库 B',
                namespace: NS_B,
                inventory_state: 'current',
                inventory_collected_at: '2026-12-15T09:00:00Z',
                num_of_drives: 0,
                num_of_slots: 0,
                num_of_ieslots: 0,
                num_of_volumes: 0,
                storage_slots: [],
                shared_ie_slots: [],
              },
            ],
          });
        }
        if (url === '/api/libraries/LIB-A/admin/context') {
          return jsonResponse(200, {
            version: 1,
            library_serial: 'LIB-A',
            namespace: NS_A,
            window: { first_retained: 1, accepting: 1 },
          });
        }
        if (url === '/api/libraries/LIB-B/admin/context') {
          return jsonResponse(200, {
            version: 1,
            library_serial: 'LIB-B',
            namespace: NS_B,
            window: { first_retained: 1, accepting: 1 },
          });
        }
        if (url.includes('/admin/library')) {
          const isA = url.includes('LIB-A');
          return jsonResponse(200, {
            version: 1,
            library_serial: isA ? 'LIB-A' : 'LIB-B',
            namespace: isA ? NS_A : NS_B,
            library: isA
              ? { library_serial: 'LIB-A', name: '库 A', inventory_state: 'uncollected' }
              : {
                  library_serial: 'LIB-B',
                  name: '库 B',
                  inventory_state: 'current',
                  inventory_collected_at: '2026-12-15T09:00:00Z',
                  num_of_drives: 0,
                  num_of_slots: 0,
                  num_of_ieslots: 0,
                  num_of_volumes: 0,
                  storage_slots: [],
                  shared_ie_slots: [],
                },
          });
        }
        return jsonResponse(200, { items: [], next: null });
      });
      global.fetch = fetchMock as unknown as typeof fetch;

      const user = userEvent.setup();
      render(
        <LibraryProvider>
          <ScopeButtons />
          <OverviewPage />
        </LibraryProvider>,
      );

      await waitFor(() => {
        expect(screen.getByText(/部分物理带库尚未采集库存/)).toBeInTheDocument();
      });

      // Switch to LIB-A (uncollected) -> shows 未采集 & 暂无共享进出口库存信息
      await user.click(await screen.findByText('库 A'));

      await waitFor(() => {
        expect(within(screen.getByTestId('metric-card-tapes')).getByText('未采集')).toBeInTheDocument();
      });
      expect(screen.getByTestId('shared-ie-slot-summary')).toHaveTextContent('—');
      expect(screen.getByText('暂无运维槽位库存信息')).toBeInTheDocument();

      // Switch to LIB-B (confirmed empty) -> shows 0
      await user.click(await screen.findByText('库 B'));

      await waitFor(() => {
        expect(within(screen.getByTestId('metric-card-tapes')).getByText('0')).toBeInTheDocument();
      });

      // Click 刷新 -> must NEVER call POST /rescan
      await user.click(screen.getByRole('button', { name: /刷新/ }));
      await waitFor(() => {
        expect(fetchCalls.some((c) => c.url.includes('/rescan') || c.method === 'POST')).toBe(false);
      });
    },
    20000,
  );

  it('keeps unknown totals distinct from zero when the library request fails', async () => {
    global.fetch = jest.fn(async () =>
      jsonResponse(503, { error: 'service_unavailable' }),
    ) as unknown as typeof fetch;
    render(<LibraryProvider><OverviewPage /></LibraryProvider>);
    expect(await screen.findByText('加载物理带库列表失败')).toBeInTheDocument();
    for (const key of ['libraries', 'tasks', 'tapes']) {
      expect(screen.getByTestId('metric-card-' + key)).toHaveTextContent('—');
    }
  });

  it(
    'preserves loaded libraries and displays partial failure banner when one library fails (AC12)',
    async () => {
      const fetchMock = jest.fn(async (url: string) => {
        if (url === '/api/admin/libraries') {
          return jsonResponse(200, {
            version: 1,
            items: [
              {
                library_serial: 'LIB-A',
                name: '库 A',
                namespace: NS_A,
                inventory_state: 'current',
                inventory_collected_at: '2026-12-15T08:00:00Z',
                num_of_drives: 1,
                num_of_slots: 2,
                num_of_ieslots: 2,
                num_of_volumes: 1,
              },
              {
                library_serial: 'LIB-B',
                name: '库 B',
                namespace: NS_B,
                inventory_state: 'current',
              },
            ],
          });
        }
        if (url.includes('LIB-B')) {
          return jsonResponse(503, { error: 'service_unavailable' });
        }
        if (url === '/api/libraries/LIB-A/admin/library') {
          return jsonResponse(200, {
            version: 1,
            library_serial: 'LIB-A',
            namespace: NS_A,
            library: {
              library_serial: 'LIB-A',
              name: '库 A',
              inventory_state: 'current',
              inventory_collected_at: '2026-12-15T08:00:00Z',
              num_of_drives: 1,
              num_of_slots: 2,
              num_of_ieslots: 2,
              num_of_volumes: 1,
            },
          });
        }
        if (url === '/api/libraries/LIB-A/admin/drives') {
          return jsonResponse(200, {
            library_serial: 'LIB-A',
            namespace: NS_A,
            items: [{ serial: 'D1', mount_state: 'loaded', barcode: 'AA001L8' }],
          });
        }
        return jsonResponse(200, { items: [], next: null });
      });
      global.fetch = fetchMock as unknown as typeof fetch;

      render(
        <LibraryProvider>
          <OverviewPage />
        </LibraryProvider>,
      );

      await waitFor(() => {
        expect(
          screen.getByText('已获取 1/2 座带库，统计仅含已加载的带库'),
        ).toBeInTheDocument();
      });
      expect(within(screen.getByTestId('metric-card-drives')).getByText('1')).toBeInTheDocument();
    },
    20000,
  );
});
