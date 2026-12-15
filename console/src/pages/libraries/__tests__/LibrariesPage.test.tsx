import React from 'react';
import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { LibraryProvider } from '@/context/LibraryContext';
import { TaskTrackerProvider, useTaskTracker } from '@/context/TaskTrackerContext';
import { loadPendingIntents } from '@/services/pendingIntents';
import LibrariesPage from '../index';

function createMemoryStorage(initial?: Record<string, string>): Storage {
  const store = new Map<string, string>(Object.entries(initial ?? {}));
  return {
    get length() {
      return store.size;
    },
    clear() {
      store.clear();
    },
    getItem(key: string) {
      return store.has(key) ? store.get(key)! : null;
    },
    key(index: number) {
      return Array.from(store.keys())[index] ?? null;
    },
    removeItem(key: string) {
      store.delete(key);
    },
    setItem(key: string, value: string) {
      store.set(key, value);
    },
  };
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

const NS1 = '11111111-1111-4111-8111-111111111111';
const NS2 = '22222222-2222-4222-8222-222222222222';
const RELEASE_OP = '33333333-3333-4333-8333-333333333333';
const LOOKUP_OP = '55555555-5555-4555-8555-555555555555';

const TrackerProbe: React.FC = () => {
  const { activeCount, pendingCount } = useTaskTracker();
  return (
    <div>
      <span data-testid="active-count">{activeCount}</span>
      <span data-testid="pending-count">{pendingCount}</span>
    </div>
  );
};

function makeBaseBootstrapHandler(
  overrides?: (url: string, init?: RequestInit) => Promise<unknown> | null,
) {
  return jest.fn(async (url: string, init?: RequestInit) => {
    if (overrides) {
      const handled = overrides(url, init);
      if (handled !== null) {
        return handled;
      }
    }
    if (url === '/api/admin/libraries') {
      return jsonResponse(200, {
        version: 1,
        items: [
          {
            library_serial: 'LIB01',
            name: '库 A',
            namespace: NS1,
            scsi_vendor_id: 'IBM',
            model: '3573-TL',
            inventory_state: 'current',
            inventory_collected_at: '2026-12-15T03:04:05Z',
            logical_partitioning_enabled: true,
            logical_library_count: 2,
            num_of_drives: 2,
            num_of_slots: 2,
            num_of_ieslots: 2,
            num_of_volumes: 3,
            drive_serials: ['D1', 'D2'],
            executor_ready: true,
          },
          {
            library_serial: 'LIB02',
            namespace: NS2,
            model: 'TS4300',
            inventory_state: 'uncollected',
            logical_partitioning_enabled: false,
          },
        ],
      });
    }
    if (url === '/api/libraries/LIB01/admin/context') {
      return jsonResponse(200, {
        version: 1,
        library_serial: 'LIB01',
        namespace: NS1,
        window: { first_retained: 1, accepting: 7 },
      });
    }
    if (url === '/api/libraries/LIB02/admin/context') {
      return jsonResponse(200, {
        version: 1,
        library_serial: 'LIB02',
        namespace: NS2,
        window: { first_retained: 1, accepting: 3 },
      });
    }
    if (url === '/api/libraries/LIB01/admin/library') {
      return jsonResponse(200, {
        version: 1,
        library_serial: 'LIB01',
        namespace: NS1,
        library: {
          library_serial: 'LIB01',
          name: '库 A',
          namespace: NS1,
          model: '3573-TL',
          scsi_vendor_id: 'IBM',
          scsi_firmware_revision: '1.23',
          inventory_state: 'current',
          inventory_collected_at: '2026-12-15T03:04:05Z',
          logical_partitioning_enabled: true,
          logical_library_count: 2,
          num_of_drives: 2,
          num_of_slots: 2,
          num_of_ieslots: 2,
          num_of_volumes: 3,
          layout_complete: true,
          storage_slots: [
            {
              address: 1001,
              display_index: 1,
              status: 'empty',
              logical_library_id: 'll-a1',
              logical_library_name: 'A1',
            },
            {
              address: 1002,
              display_index: 2,
              status: 'data',
              barcode: 'AA002L8',
              logical_library_id: 'll-a2',
              logical_library_name: 'A2',
            },
          ],
          shared_ie_slots: [
            { address: 16, display_index: 1, status: 'data', barcode: 'AA001L8' },
            { address: 17, display_index: 2, status: 'empty' },
          ],
          robot_media: [{ address: 1, barcode: 'AA009L8', status: 'data' }],
          drive_serials: ['D1', 'D2'],
          executor_ready: true,
        },
      });
    }
    if (url === '/api/libraries/LIB02/admin/library') {
      return jsonResponse(200, {
        version: 1,
        library_serial: 'LIB02',
        namespace: NS2,
        library: {
          library_serial: 'LIB02',
          namespace: NS2,
          model: 'TS4300',
          inventory_state: 'current',
          num_of_slots: 20,
          layout_complete: false,
          storage_slots: [{ address: 2001, display_index: 1, status: 'reserved', reserved: true }],
          shared_ie_slots: null,
        },
      });
    }
    if (url === '/api/libraries/LIB01/admin/drives') {
      return jsonResponse(200, {
        library_serial: 'LIB01',
        namespace: NS1,
        items: [
          {
            serial: 'D1',
            address: 256,
            mount_state: 'loaded',
            barcode: 'AA001L8',
            service_state: 'ready',
            logical_library_id: 'll-a1',
          },
          {
            serial: 'D2',
            address: 257,
            mount_state: 'empty',
            service_state: 'idle',
            logical_library_id: 'll-a2',
          },
        ],
      });
    }
    if (url === '/api/libraries/LIB01/admin/logical-libraries') {
      return jsonResponse(200, {
        version: 1,
        library_serial: 'LIB01',
        namespace: NS1,
        items: [
          {
            version: 1,
            id: 'll-a1',
            name: 'A1',
            revision: 1,
            resources: { drives: ['D1'], storage_slots: [1001], ie_slots: [] },
          },
          {
            version: 1,
            id: 'll-a2',
            name: 'A2',
            revision: 1,
            resources: { drives: ['D2'], storage_slots: [1002], ie_slots: [] },
          },
        ],
      });
    }
    if (url.includes('/admin/drives') || url.includes('/admin/tapes') || url.includes('/admin/logical-libraries') || url.includes('/admin/tasks')) {
      return jsonResponse(200, { items: [], next: null });
    }
    throw new Error(`Unexpected fetch: ${init?.method ?? 'GET'} ${url}`);
  });
}

describe('LibrariesPage (P02 物理带库)', () => {
  const originalFetch = global.fetch;

  afterEach(() => {
    global.fetch = originalFetch;
    jest.restoreAllMocks();
  });

  it(
    'renders P02 table columns, 6 detail tabs, handoff unknown notice, and slot view with shared I/E preserved across logical library filter (AC01, AC13)',
    async () => {
      const navigated: string[] = [];
      const fetchMock = makeBaseBootstrapHandler();
      global.fetch = fetchMock as unknown as typeof fetch;
      const storage = createMemoryStorage();
      const user = userEvent.setup();

      render(
        <LibraryProvider onNavigate={(p) => navigated.push(p)}>
          <TaskTrackerProvider storage={storage}>
            <LibrariesPage />
          </TaskTrackerProvider>
        </LibraryProvider>,
      );

      await waitFor(() => {
        expect(screen.getByText('库 A')).toBeInTheDocument();
        expect(screen.getByText('LIB02')).toBeInTheDocument();
      });

      const row = screen.getByText('库 A').closest('tr')!;
      await user.click(within(row).getByRole('button', { name: /详情/ }));

      const drawer = await screen.findByRole('dialog');
      await waitFor(() => {
        expect(within(drawer).getByText('1.23')).toBeInTheDocument();
      });

      // Basic info tab: maintenance explanation + 交还状态未知 + no internal topology text
      expect(within(drawer).getByText('交还状态未知')).toBeInTheDocument();
      expect(
        within(drawer).getByText(/影响整座物理带库；执行期间已有目录保留，驱动器内介质原位保留/),
      ).toBeInTheDocument();
      expect(drawer.textContent ?? '').not.toMatch(/owner_epoch|active_node|Node 1|FDB/i);

      // Verify all 6 tabs exist
      expect(within(drawer).getByRole('tab', { name: '基本信息' })).toBeInTheDocument();
      expect(within(drawer).getByRole('tab', { name: '槽位视图' })).toBeInTheDocument();
      expect(within(drawer).getByRole('tab', { name: /驱动器/ })).toBeInTheDocument();
      expect(within(drawer).getByRole('tab', { name: /磁带/ })).toBeInTheDocument();
      expect(within(drawer).getByRole('tab', { name: /逻辑带库/ })).toBeInTheDocument();
      expect(within(drawer).getByRole('tab', { name: /相关任务/ })).toBeInTheDocument();

      // Switch to 槽位视图 tab
      await user.click(within(drawer).getByRole('tab', { name: '槽位视图' }));

      await waitFor(() => {
        expect(within(drawer).getByText('逻辑示意')).toBeInTheDocument();
      });

      // Robot media separately labeled
      expect(within(drawer).getByTestId('slot-view-robot-media')).toHaveTextContent('AA009L8');

      // Shared I/E section
      expect(within(drawer).getByTestId('shared-ie-section-title')).toHaveTextContent('共享 I/E 槽位');
      expect(within(drawer).getByTestId('shared-ie-section-count')).toHaveTextContent('已占用 1 / 共 2');
      expect(within(drawer).getByText('由 库 A 内所有逻辑带库共用')).toBeInTheDocument();

      // Switch logical library filter to A1 -> upper section updates, lower shared I/E remains unchanged and has no A1 in title (AC13)
      const logicalSelect = within(drawer).getByRole('combobox', { name: '槽位视图逻辑库筛选' });
      await user.click(logicalSelect);
      await user.click(await screen.findByText('A1'));

      await waitFor(() => {
        expect(within(drawer).getByText('驱动器与存储槽位 · A1')).toBeInTheDocument();
      });
      expect(within(drawer).getByTestId('shared-ie-section-title')).toHaveTextContent('共享 I/E 槽位');
      expect(within(drawer).getByTestId('shared-ie-section-title').textContent).not.toContain('A1');
      expect(within(drawer).getByTestId('shared-ie-section-count')).toHaveTextContent('已占用 1 / 共 2');

      // Clicking 查看磁带 in shared I/E navigates to /tapes with barcode
      await user.click(within(drawer).getByRole('button', { name: '查看磁带' }));
      expect(navigated).toContain('/tapes?barcode=AA001L8');
    },
    20000,
  );

  it(
    'shows 暂无完整槽位布局 without fabricating empty slots when layout_complete is false and shows uncollected shared I/E notice (AC04)',
    async () => {
      const fetchMock = makeBaseBootstrapHandler();
      global.fetch = fetchMock as unknown as typeof fetch;
      const user = userEvent.setup();

      render(
        <LibraryProvider>
          <TaskTrackerProvider storage={createMemoryStorage()}>
            <LibrariesPage />
          </TaskTrackerProvider>
        </LibraryProvider>,
      );

      await waitFor(() => {
        expect(screen.getByText('LIB02')).toBeInTheDocument();
      });

      const row = screen.getByText('LIB02').closest('tr')!;
      await user.click(within(row).getByRole('button', { name: /详情/ }));

      const drawer = await screen.findByRole('dialog');
      await user.click(await within(drawer).findByRole('tab', { name: '槽位视图' }));

      await waitFor(() => {
        expect(within(drawer).getByText('暂无完整槽位布局')).toBeInTheDocument();
      });

      // Only the 1 known reserved slot is rendered (NOT 20 fabricated empty slots)
      expect(within(drawer).getByTestId('storage-slot-2001')).toHaveTextContent('已预留');
      expect(within(drawer).queryByTestId('storage-slot-2002')).not.toBeInTheDocument();

      // Uncollected shared I/E displays — and 暂无共享进出口库存信息
      expect(within(drawer).getByTestId('shared-ie-section-count')).toHaveTextContent('—');
      expect(within(drawer).getByText('暂无共享进出口库存信息')).toBeInTheDocument();
    },
    20000,
  );

  it(
    'triggers 重新盘点 with canonical ManagementRequest envelope, tracks 202 task, and persists Pending Intent on network failure',
    async () => {
      let rescanCalls = 0;
      const capturedBodies: string[] = [];

      const fetchMock = makeBaseBootstrapHandler((url, init) => {
        if (url === '/api/libraries/LIB01/admin/library/rescan' && init?.method === 'POST') {
          rescanCalls += 1;
          const bodyStr = String(init.body ?? '');
          capturedBodies.push(bodyStr);
          const parsed = JSON.parse(bodyStr);
          if (rescanCalls === 1) {
            return Promise.resolve(
              jsonResponse(202, {
                version: 1,
                library_serial: 'LIB01',
                namespace: NS1,
                operation: parsed.operation,
                epoch: 7,
                request: parsed,
                fingerprint: 'a'.repeat(64),
                status: 'queued',
                created_at_millis: 1700000000000,
                completed_at_millis: null,
                owner_epoch: 0,
                result: null,
              }),
            );
          }
          return Promise.reject(new TypeError('Failed to fetch'));
        }
        return null;
      });
      global.fetch = fetchMock as unknown as typeof fetch;
      const storage = createMemoryStorage();
      const user = userEvent.setup();

      render(
        <LibraryProvider>
          <TaskTrackerProvider storage={storage}>
            <TrackerProbe />
            <LibrariesPage />
          </TaskTrackerProvider>
        </LibraryProvider>,
      );

      await waitFor(() => {
        expect(screen.getByText('库 A')).toBeInTheDocument();
      });

      const row = screen.getByText('库 A').closest('tr')!;
      await user.click(within(row).getByRole('button', { name: /重新盘点/ }));

      await waitFor(() => {
        expect(screen.getByTestId('active-count')).toHaveTextContent('1');
      });

      const firstParsed = JSON.parse(capturedBodies[0]);
      expect(capturedBodies[0]).toBe(
        `{"change":{"kind":"library-rescan"},"epoch":7,"library":"LIB01","namespace":"${NS1}","operation":"${firstParsed.operation}","version":1}`,
      );

      // Second rescan triggers network failure -> persisted as Pending Intent
      await user.click(within(row).getByRole('button', { name: /重新盘点/ }));

      await waitFor(() => {
        expect(screen.getByTestId('pending-count')).toHaveTextContent('1');
      });

      const intents = loadPendingIntents(storage);
      expect(intents).toHaveLength(1);
      expect(intents[0].kind).toBe('library-rescan');
      expect(intents[0].status).toBe('result_unknown');
    },
    20000,
  );

  it(
    'supports Release/Acquire/Status lookup via 更多 maintenance menu and sanitizes 405 FDB error via formatUserFacingError',
    async () => {
      const handoffPutCalls: Array<{ url: string; body: string }> = [];
      let releaseAttempts = 0;

      const fetchMock = makeBaseBootstrapHandler((url, init) => {
        if (url.startsWith('/api/libraries/LIB01/admin/library/handoffs/') && init?.method === 'PUT') {
          const bodyStr = String(init.body ?? '');
          handoffPutCalls.push({ url, body: bodyStr });
          const op = url.split('/').pop()!;
          const parsed = JSON.parse(bodyStr);
          if (parsed.action === 'release') {
            releaseAttempts += 1;
            if (releaseAttempts === 1) {
              return Promise.resolve(
                jsonResponse(200, {
                  library_serial: 'LIB01',
                  namespace: NS1,
                  operation: op,
                  release: null,
                  phase: 'released',
                  devices: ['LIB01', 'D1'],
                  detail: '已移交外部应用',
                }),
              );
            }
            return Promise.resolve(
              jsonResponse(405, {
                error: '带库交还与加载需要逐驱动器 FDB writer',
              }),
            );
          }
          return Promise.resolve(
            jsonResponse(202, {
              library_serial: 'LIB01',
              namespace: NS1,
              operation: op,
              release: parsed.release,
              phase: 'loading',
              devices: ['LIB01', 'D1'],
              detail: '正在接管驱动器',
            }),
          );
        }
        if (
          url === `/api/libraries/LIB01/admin/library/handoffs/${LOOKUP_OP}` &&
          init?.method === 'GET'
        ) {
          return Promise.resolve(
            jsonResponse(200, {
              library_serial: 'LIB01',
              namespace: NS1,
              operation: LOOKUP_OP,
              release: RELEASE_OP,
              phase: 'blocked',
              devices: ['LIB01', 'D1'],
              detail: '外部应用仍持有驱动器预留',
            }),
          );
        }
        return null;
      });
      global.fetch = fetchMock as unknown as typeof fetch;
      const storage = createMemoryStorage();
      const user = userEvent.setup();

      render(
        <LibraryProvider>
          <TaskTrackerProvider storage={storage}>
            <LibrariesPage />
          </TaskTrackerProvider>
        </LibraryProvider>,
      );

      await waitFor(() => {
        expect(screen.getByText('库 A')).toBeInTheDocument();
      });

      // Open 更多 -> 整库交还 (Release)
      const row = screen.getByText('库 A').closest('tr')!;
      await user.click(within(row).getByRole('button', { name: /更多/ }));
      await user.click(await screen.findByText('整库交还 (Release)'));

      const modal = await screen.findByRole('dialog');
      const confirmBtn = within(modal).getByRole('button', { name: '确认执行' });
      expect(confirmBtn).toBeDisabled();

      await user.type(within(modal).getByPlaceholderText('请输入 LIB01 以确认'), 'LIB01');
      await user.click(within(modal).getByRole('checkbox'));
      await user.click(confirmBtn);

      await waitFor(() => {
        expect(screen.getByText('已移交外部应用')).toBeInTheDocument();
      });
      const releaseOpUuid = handoffPutCalls[0].url.split('/').pop()!;

      // Use shortcut button in status drawer to open Acquire with auto-filled release UUID
      await user.click(screen.getByRole('button', { name: /使用此回执发起重新接管/ }));
      const acquireDrawer = await screen.findByRole('dialog');
      const releaseInput = within(acquireDrawer).getByLabelText(/原交还回执编号/) as HTMLInputElement;
      expect(releaseInput.value).toBe(releaseOpUuid);

      await user.click(within(acquireDrawer).getByRole('button', { name: '提交接管' }));
      await waitFor(() => {
        expect(screen.getByText('正在接管驱动器')).toBeInTheDocument();
      });

      // Lookup an arbitrary handoff operation UUID
      const activeDrawer = screen.getByRole('dialog');
      const lookupInput = within(activeDrawer).getByLabelText(/交还操作编号/);
      await user.clear(lookupInput);
      await user.type(lookupInput, LOOKUP_OP);
      await user.click(within(activeDrawer).getByRole('button', { name: /查询状态$/ }));

      await waitFor(() => {
        expect(screen.getByText('外部应用仍持有驱动器预留')).toBeInTheDocument();
      });

      // Close drawer and trigger 405 -> formatted via formatUserFacingError (no FDB text leaked!)
      await user.click(within(activeDrawer).getByRole('button', { name: 'Close' }));
      await user.click(within(row).getByRole('button', { name: /更多/ }));
      await user.click(await screen.findByText('整库交还 (Release)'));
      const modal2 = await screen.findByRole('dialog');
      await user.type(within(modal2).getByPlaceholderText('请输入 LIB01 以确认'), 'LIB01');
      await user.click(within(modal2).getByRole('checkbox'));
      await user.click(within(modal2).getByRole('button', { name: '确认执行' }));

      await waitFor(() => {
        expect(screen.getByText('当前暂不支持变更操作，请稍后再试')).toBeInTheDocument();
      });
      expect(document.body.textContent ?? '').not.toMatch(/FDB/i);
    },
    25000,
  );
});
