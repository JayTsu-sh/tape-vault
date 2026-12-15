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

function makeBaseBootstrapHandler(overrides?: (url: string, init?: RequestInit) => Promise<unknown> | null) {
  return jest.fn(async (url: string, init?: RequestInit) => {
    if (overrides) {
      const handled = overrides(url, init);
      if (handled !== null) {
        return handled;
      }
    }
    if (url === '/api/cluster') {
      return jsonResponse(200, {
        id: 1,
        role: 'Leader',
        leader: 1,
        term: 5,
        applied_index: 42,
        default_library: 'LIB01',
      });
    }
    if (url === '/api/readyz') {
      return jsonResponse(200, { ready: true, mode: 'fdb-owner-writable' });
    }
    if (url === '/api/admin/libraries') {
      return jsonResponse(200, {
        version: 1,
        items: [
          {
            library_serial: 'LIB01',
            namespace: NS1,
            model: '3573-TL',
            owner_epoch: 5,
            drive_level_ha: true,
            num_of_drives: 2,
            num_of_slots: 40,
            num_of_ieslots: 3,
            num_of_volumes: 10,
            drive_serials: ['DRV1', 'DRV2'],
            active_node: 1,
            executor_ready: true,
          },
          {
            library_serial: 'LIB02',
            namespace: NS2,
            model: 'TS4300',
            owner_epoch: 2,
            drive_level_ha: true,
            num_of_drives: 1,
            num_of_slots: 24,
            num_of_ieslots: 2,
            num_of_volumes: 4,
            drive_serials: ['DRV3'],
            active_node: 2,
            executor_ready: true,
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
          namespace: NS1,
          model: '3573-TL',
          scsi_vendor_id: 'IBM',
          scsi_product_id: '3573-TL',
          scsi_firmware_revision: '1.23',
          owner_epoch: 5,
          drive_level_ha: true,
          num_of_drives: 2,
          num_of_slots: 40,
          num_of_ieslots: 3,
          num_of_volumes: 10,
          drive_serials: ['DRV1', 'DRV2'],
          active_node: 1,
          executor_ready: true,
          inventory: {
            owner: 1,
            round: 9,
            observed_at: '2026-01-02T03:04:05Z',
          },
        },
      });
    }
    throw new Error(`Unexpected fetch: ${init?.method ?? 'GET'} ${url}`);
  });
}

describe('LibrariesPage', () => {
  const originalFetch = global.fetch;

  afterEach(() => {
    global.fetch = originalFetch;
    jest.restoreAllMocks();
  });

  it(
    'renders physical libraries table and opens right-side detail drawer with inventory summary and management epoch',
    async () => {
      const fetchMock = makeBaseBootstrapHandler();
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
        expect(screen.getByText('LIB01')).toBeInTheDocument();
        expect(screen.getByText('LIB02')).toBeInTheDocument();
      });

      const row = screen.getByText('LIB01').closest('tr')!;
      await user.click(within(row).getByRole('button', { name: /详情$/ }));

      const drawer = await screen.findByRole('dialog');
      await waitFor(() => {
        expect(within(drawer).getByText('2026-01-02T03:04:05Z')).toBeInTheDocument();
      });
      expect(within(drawer).getByText(NS1)).toBeInTheDocument();
      expect(within(drawer).getByText(/DRV1/)).toBeInTheDocument();
      expect(within(drawer).getByText('7')).toBeInTheDocument();
    },
    20000,
  );

  it(
    'triggers Rescan with canonical ManagementRequest envelope, tracks 202 task, and persists Pending Intent on network failure',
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
        expect(screen.getByText('LIB01')).toBeInTheDocument();
      });

      const row = screen.getByText('LIB01').closest('tr')!;
      await user.click(within(row).getByRole('button', { name: /重扫/ }));

      await waitFor(() => {
        expect(screen.getByTestId('active-count')).toHaveTextContent('1');
      });

      const firstParsed = JSON.parse(capturedBodies[0]);
      expect(capturedBodies[0]).toBe(
        `{"change":{"kind":"library-rescan"},"epoch":7,"library":"LIB01","namespace":"${NS1}","operation":"${firstParsed.operation}","version":1}`,
      );

      // Second rescan triggers network failure -> persisted as Pending Intent
      await user.click(within(row).getByRole('button', { name: /重扫/ }));

      await waitFor(() => {
        expect(screen.getByTestId('pending-count')).toHaveTextContent('1');
      });

      const intents = loadPendingIntents(storage);
      expect(intents).toHaveLength(1);
      expect(intents[0].kind).toBe('library-rescan');
      expect(intents[0].status).toBe('result_unknown');
      expect(intents[0].path).toBe('/libraries/LIB01/admin/library/rescan');
      expect(intents[0].statusPath).toBe(
        `/libraries/LIB01/admin/tasks/7/${intents[0].operation}`,
      );
    },
    20000,
  );

  it(
    'gates Release behind DestructiveConfirmModal, submits release, auto-fills release UUID in Acquire, and supports handoff status lookup',
    async () => {
      const handoffPutCalls: Array<{ url: string; body: string }> = [];

      const fetchMock = makeBaseBootstrapHandler((url, init) => {
        if (url.startsWith('/api/libraries/LIB01/admin/library/handoffs/') && init?.method === 'PUT') {
          const bodyStr = String(init.body ?? '');
          handoffPutCalls.push({ url, body: bodyStr });
          const op = url.split('/').pop()!;
          const parsed = JSON.parse(bodyStr);
          if (parsed.action === 'release') {
            return Promise.resolve(
              jsonResponse(200, {
                library_serial: 'LIB01',
                namespace: NS1,
                operation: op,
                release: null,
                phase: 'released',
                owner_epoch: 5,
                devices: ['LIB01', 'DRV1'],
                detail: '已移交外部应用',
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
              owner_epoch: 6,
              devices: ['LIB01', 'DRV1'],
              detail: '正在接管驱动器',
            }),
          );
        }
        if (url === `/api/libraries/LIB01/admin/library/handoffs/${LOOKUP_OP}` && init?.method === 'GET') {
          return Promise.resolve(
            jsonResponse(200, {
              library_serial: 'LIB01',
              namespace: NS1,
              operation: LOOKUP_OP,
              release: RELEASE_OP,
              phase: 'blocked',
              owner_epoch: 6,
              devices: ['LIB01', 'DRV1'],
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
        expect(screen.getByText('LIB01')).toBeInTheDocument();
      });

      const row = screen.getByText('LIB01').closest('tr')!;
      await user.click(within(row).getByRole('button', { name: /交还$/ }));

      const modal = await screen.findByRole('dialog');
      const confirmBtn = within(modal).getByRole('button', { name: '确认执行' });
      expect(confirmBtn).toBeDisabled();
      expect(handoffPutCalls).toHaveLength(0);

      await user.type(within(modal).getByPlaceholderText('请输入 LIB01 以确认'), 'LIB01');
      await user.click(within(modal).getByRole('checkbox'));
      expect(confirmBtn).toBeEnabled();
      await user.click(confirmBtn);

      await waitFor(() => {
        expect(handoffPutCalls).toHaveLength(1);
      });
      expect(handoffPutCalls[0].body).toBe('{"action":"release"}');
      const releaseOpUuid = handoffPutCalls[0].url.split('/').pop()!;

      // Handoff status drawer shows returned phase & receipt UUID
      await waitFor(() => {
        expect(screen.getByText('已移交外部应用')).toBeInTheDocument();
      });

      // Close status drawer and open Acquire drawer -> release UUID auto-filled
      const statusDrawer = screen.getByRole('dialog');
      await user.click(within(statusDrawer).getByRole('button', { name: 'Close' }));

      await user.click(within(row).getByRole('button', { name: /接管/ }));
      const acquireDrawer = await screen.findByRole('dialog');
      const releaseInput = within(acquireDrawer).getByLabelText(/原交还回执 UUID/) as HTMLInputElement;
      expect(releaseInput.value).toBe(releaseOpUuid);

      await user.click(within(acquireDrawer).getByRole('button', { name: '提交接管' }));
      await waitFor(() => {
        expect(handoffPutCalls).toHaveLength(2);
      });
      expect(handoffPutCalls[1].body).toBe(`{"action":"acquire","release":"${releaseOpUuid}"}`);
      await waitFor(() => {
        expect(screen.getByText('正在接管驱动器')).toBeInTheDocument();
      });

      // Lookup an arbitrary handoff operation UUID
      const activeDrawer = screen.getByRole('dialog');
      const lookupInput = within(activeDrawer).getByLabelText(/交还操作 UUID/);
      await user.clear(lookupInput);
      await user.type(lookupInput, LOOKUP_OP);
      await user.click(within(activeDrawer).getByRole('button', { name: /查询状态$/ }));

      await waitFor(() => {
        expect(screen.getByText('外部应用仍持有驱动器预留')).toBeInTheDocument();
      });
    },
    25000,
  );

  it(
    'persists Pending Intent with handoff statusPath when Release disconnects and displays verbatim 405 read-only error',
    async () => {
      let attempt = 0;
      const fetchMock = makeBaseBootstrapHandler((url, init) => {
        if (url.startsWith('/api/libraries/LIB01/admin/library/handoffs/') && init?.method === 'PUT') {
          attempt += 1;
          if (attempt === 1) {
            return Promise.reject(new TypeError('network timeout'));
          }
          return Promise.resolve(
            jsonResponse(405, {
              error: '带库交还与加载需要逐驱动器 FDB writer',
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
        expect(screen.getByText('LIB01')).toBeInTheDocument();
      });

      // Attempt 1: Release network timeout -> persisted Pending Intent with handoff statusPath
      const row = screen.getByText('LIB01').closest('tr')!;
      await user.click(within(row).getByRole('button', { name: /交还$/ }));
      let modal = await screen.findByRole('dialog');
      await user.type(within(modal).getByPlaceholderText('请输入 LIB01 以确认'), 'LIB01');
      await user.click(within(modal).getByRole('checkbox'));
      await user.click(within(modal).getByRole('button', { name: '确认执行' }));

      await waitFor(() => {
        const intents = loadPendingIntents(storage);
        expect(intents).toHaveLength(1);
        expect(intents[0].statusPath).toBe(
          `/libraries/LIB01/admin/library/handoffs/${intents[0].operation}`,
        );
      });

      // Attempt 2: Release 405 read-only -> verbatim backend error displayed
      await user.click(within(row).getByRole('button', { name: /交还$/ }));
      modal = await screen.findByRole('dialog');
      await user.type(within(modal).getByPlaceholderText('请输入 LIB01 以确认'), 'LIB01');
      await user.click(within(modal).getByRole('checkbox'));
      await user.click(within(modal).getByRole('button', { name: '确认执行' }));

      await waitFor(() => {
        expect(
          screen.getByText(/带库交还与加载需要逐驱动器 FDB writer/),
        ).toBeInTheDocument();
      });
    },
    25000,
  );

  it('disables rescan, release, and acquire buttons when cluster is in read-only mode', async () => {
    const baseFetch = makeBaseBootstrapHandler();
    global.fetch = jest.fn(async (url: string, init?: RequestInit) => {
      if (url === '/api/readyz') {
        return jsonResponse(200, { ready: true, mode: 'fdb-readonly' });
      }
      return baseFetch(url, init);
    }) as unknown as typeof fetch;

    render(
      <LibraryProvider>
        <TaskTrackerProvider storage={createMemoryStorage()}>
          <LibrariesPage />
        </TaskTrackerProvider>
      </LibraryProvider>,
    );

    await waitFor(() => {
      expect(screen.getByText('LIB01')).toBeInTheDocument();
    });

    const row = screen.getByText('LIB01').closest('tr')!;
    expect(within(row).getByRole('button', { name: /重扫/ })).toBeDisabled();
    expect(within(row).getByRole('button', { name: /交还$/ })).toBeDisabled();
    expect(within(row).getByRole('button', { name: /接管/ })).toBeDisabled();
  });
});
