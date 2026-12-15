import React from 'react';
import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { LibraryProvider } from '@/context/LibraryContext';
import { TaskTrackerProvider } from '@/context/TaskTrackerContext';
import { PENDING_INTENTS_STORAGE_KEY } from '@/services/pendingIntents';
import type { EnrichedTape } from '@/services/tapesApi';
import TapesPage from '../index';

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

const SERIAL = 'LIB01';
const NS = '11111111-1111-4111-8111-111111111111';
const POOL_ID = '22222222-2222-4222-8222-222222222222';
const VOL_ID = '33333333-3333-4333-8333-333333333333';
const LL_ID = '44444444-4444-4444-8444-444444444444';

const UNASSIGNED_TAPE: EnrichedTape = {
  barcode: 'T00001L8',
  library_serial: SERIAL,
  namespace: NS,
  pool_id: null,
  pool_name: null,
  volume_uuid: null,
  assignment: null,
  presence: 'observed',
  status: 'ok',
  state: 'appendable',
  online: null,
  blacklisted: false,
  location_kind: 'homeslot',
  address: 1001,
  usable: 12_000_000_000_000,
  used: 0,
  available: 12_000_000_000_000,
};

const POOLED_TAPE: EnrichedTape = {
  barcode: 'T00002L8',
  library_serial: SERIAL,
  namespace: NS,
  pool_id: POOL_ID,
  pool_name: 'archive-pool',
  volume_uuid: VOL_ID,
  assignment: {
    pool: POOL_ID,
    barcode: 'T00002L8',
    volume: VOL_ID,
    revision: 3,
    online: true,
    blacklisted: false,
  },
  presence: 'observed',
  status: 'ok',
  state: 'appendable',
  online: true,
  offline: false,
  blacklisted: false,
  location_kind: 'homeslot',
  address: 1002,
  usable: 12_000_000_000_000,
  used: 4_000_000_000_000,
  available: 8_000_000_000_000,
  reclaimable: 25,
  reclaimable_bytes: 1_000_000_000_000,
  live_bytes: 3_000_000_000_000,
  live_data_objects: 120,
};

function makeAcceptedTask(rawBody: string) {
  const parsed = JSON.parse(rawBody);
  return {
    version: 1,
    library_serial: SERIAL,
    namespace: NS,
    operation: parsed.operation,
    epoch: parsed.epoch,
    request: parsed,
    fingerprint: 'f'.repeat(64),
    status: 'queued',
    created_at_millis: 1700000000000,
    completed_at_millis: null,
    owner_epoch: 0,
    result: null,
  };
}

interface MockFetchOptions {
  tapes?: EnrichedTape[];
  onWrite?: (url: string, init: RequestInit) => Promise<ReturnType<typeof jsonResponse>> | ReturnType<typeof jsonResponse>;
}

function createBaseFetchMock(options: MockFetchOptions = {}) {
  const tapes = options.tapes ?? [UNASSIGNED_TAPE, POOLED_TAPE];
  const calls: Array<{ url: string; method: string; headers: Record<string, string>; body?: string }> = [];

  const fetchMock = jest.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input);
    const method = (init?.method ?? 'GET').toUpperCase();
    const headers = (init?.headers ?? {}) as Record<string, string>;
    const body = typeof init?.body === 'string' ? init.body : undefined;
    calls.push({ url, method, headers, body });

    if (url === '/api/cluster') {
      return jsonResponse(200, {
        id: 1,
        role: 'Leader',
        leader: 1,
        term: 1,
        applied_index: 10,
        default_library: SERIAL,
        libraries: [{ serial: SERIAL, changer_serial: SERIAL }],
      });
    }
    if (url === '/api/readyz') {
      return jsonResponse(200, { ready: true, mode: 'fdb-owner-writable' });
    }
    if (url === '/api/admin/libraries') {
      return jsonResponse(200, {
        version: 1,
        items: [{ library_serial: SERIAL, namespace: NS, num_of_drives: 2 }],
      });
    }
    if (url === `/api/libraries/${SERIAL}/admin/context`) {
      return jsonResponse(200, {
        version: 1,
        library_serial: SERIAL,
        namespace: NS,
        window: { first_retained: 1, accepting: 5 },
      });
    }
    if (url.startsWith(`/api/libraries/${SERIAL}/admin/pools?`)) {
      return jsonResponse(200, {
        library_serial: SERIAL,
        namespace: NS,
        items: [{ id: POOL_ID, name: 'archive-pool', revision: 1 }],
        next: null,
      });
    }
    if (url === `/api/libraries/${SERIAL}/admin/logical-libraries`) {
      return jsonResponse(200, {
        version: 1,
        library_serial: SERIAL,
        namespace: NS,
        items: [{ id: LL_ID, name: 'll-prod', revision: 1 }],
      });
    }
    if (url.startsWith(`/api/libraries/${SERIAL}/admin/pools/${POOL_ID}/tapes?`) ||
        url === `/api/libraries/${SERIAL}/admin/pools/${POOL_ID}/tapes`) {
      return jsonResponse(200, {
        version: 1,
        library_serial: SERIAL,
        namespace: NS,
        pool: POOL_ID,
        items: tapes.filter((t) => t.pool_id === POOL_ID),
        next: null,
      });
    }
    if (url.startsWith(`/api/libraries/${SERIAL}/admin/tapes?`) ||
        url === `/api/libraries/${SERIAL}/admin/tapes`) {
      return jsonResponse(200, {
        version: 1,
        library_serial: SERIAL,
        namespace: NS,
        items: tapes,
        next: null,
      });
    }
    if (url === `/api/libraries/${SERIAL}/admin/pools/${POOL_ID}/tapes/${POOLED_TAPE.barcode}`) {
      return jsonResponse(200, {
        version: 1,
        library_serial: SERIAL,
        namespace: NS,
        tape: POOLED_TAPE,
      });
    }
    if (url === `/api/libraries/${SERIAL}/admin/tapes/${UNASSIGNED_TAPE.barcode}`) {
      return jsonResponse(200, {
        version: 1,
        library_serial: SERIAL,
        namespace: NS,
        tape: UNASSIGNED_TAPE,
      });
    }
    if (url.startsWith(`/api/libraries/${SERIAL}/admin/policy?kind=tape&target=`)) {
      return jsonResponse(200, {
        library_serial: SERIAL,
        namespace: NS,
        kind: 'tape',
        target: POOLED_TAPE.barcode,
        policy: { revision: 3, online: true, blacklisted: false },
      });
    }

    if (method === 'POST') {
      if (options.onWrite) {
        return options.onWrite(url, init ?? {});
      }
      return jsonResponse(202, makeAcceptedTask(body ?? '{}'));
    }

    return jsonResponse(404, { error: 'not_found', detail: url });
  });

  return { fetchMock, calls };
}

function renderTapesPage(storage?: Storage) {
  return render(
    <LibraryProvider>
      <TaskTrackerProvider storage={storage}>
        <TapesPage />
      </TaskTrackerProvider>
    </LibraryProvider>,
  );
}

describe('TapesPage', () => {
  const originalFetch = global.fetch;

  afterEach(() => {
    global.fetch = originalFetch;
    jest.restoreAllMocks();
  });

  it('loads tape inventory, toggles decimal vs binary capacity units, and opens detail drawer with policy', async () => {
    const { fetchMock, calls } = createBaseFetchMock();
    global.fetch = fetchMock as unknown as typeof fetch;

    const user = userEvent.setup();
    renderTapesPage(createMemoryStorage());

    await waitFor(() => {
      expect(screen.getByText('T00001L8')).toBeInTheDocument();
      expect(screen.getByText('T00002L8')).toBeInTheDocument();
    });

    // Decimal unit by default: 12_000_000_000_000 bytes -> 12.00 TB
    expect(screen.getAllByText(/12\.00 TB/).length).toBeGreaterThan(0);

    // Toggle to binary (TiB/GiB)
    await user.click(screen.getByText('二进制 (TiB/GiB)'));
    await waitFor(() => {
      expect(screen.getAllByText(/10\.91 TiB/).length).toBeGreaterThan(0);
    });

    // Barcode search filters rows
    const searchInput = screen.getByPlaceholderText(/搜索条码/);
    await user.type(searchInput, 'T00002');
    await waitFor(() => {
      expect(screen.queryByText('T00001L8')).not.toBeInTheDocument();
      expect(screen.getByText('T00002L8')).toBeInTheDocument();
    });

    // Click barcode / detail button to open detail drawer
    await user.click(screen.getByRole('button', { name: /详\s*情/ }));
    const detailDrawer = await screen.findByRole('dialog');
    await waitFor(() => {
      expect(within(detailDrawer).getByText(/磁带详情/)).toBeInTheDocument();
      expect(within(detailDrawer).getByText('archive-pool')).toBeInTheDocument();
      expect(within(detailDrawer).getByText('磁带策略（/admin/policy）')).toBeInTheDocument();
    });

    // Verify policy endpoint called with URL_SAFE_NO_PAD base64('T00002L8') = 'VDAwMDAyTDg'
    expect(
      calls.some((c) => c.url === `/api/libraries/${SERIAL}/admin/policy?kind=tape&target=VDAwMDAyTDg`),
    ).toBe(true);
  });

  it('routes unassigned vs pooled Move to strict hierarchy endpoints with canonical JSON', async () => {
    const { fetchMock, calls } = createBaseFetchMock();
    global.fetch = fetchMock as unknown as typeof fetch;

    const user = userEvent.setup();
    renderTapesPage(createMemoryStorage());

    await waitFor(() => {
      expect(screen.getByText('T00001L8')).toBeInTheDocument();
    });

    // 1. Move unassigned tape T00001L8 -> ieslot
    const unassignedRow = screen.getByText('T00001L8').closest('tr')!;
    await user.click(within(unassignedRow).getByRole('button', { name: /移\s*动/ }));

    const drawer = await screen.findByRole('dialog');
    await user.click(within(drawer).getByText(/I\/E 槽/));
    await user.click(within(drawer).getByRole('button', { name: '提交移动' }));

    await waitFor(() => {
      const moveCall = calls.find(
        (c) => c.method === 'POST' && c.url === `/api/libraries/${SERIAL}/admin/tapes/T00001L8/move`,
      );
      expect(moveCall).toBeDefined();
      expect(moveCall!.body).toContain(
        '"destination":"ieslot","kind":"media-move","pool":null,"revision":null,"volume":null',
      );
      expect(moveCall!.headers['x-tapers-catalog-namespace']).toBe(NS);
    });

    // 2. Move pooled tape T00002L8 -> homeslot
    const pooledRow = screen.getByText('T00002L8').closest('tr')!;
    await user.click(within(pooledRow).getByRole('button', { name: /移\s*动/ }));

    const drawer2 = await screen.findByRole('dialog');
    await user.click(within(drawer2).getByRole('button', { name: '提交移动' }));

    await waitFor(() => {
      const pooledMoveCall = calls.find(
        (c) =>
          c.method === 'POST' &&
          c.url === `/api/libraries/${SERIAL}/admin/pools/${POOL_ID}/tapes/T00002L8/move`,
      );
      expect(pooledMoveCall).toBeDefined();
      expect(pooledMoveCall!.body).toContain(
        `"destination":"homeslot","kind":"media-move","pool":"${POOL_ID}","revision":3,"volume":"${VOL_ID}"`,
      );
    });
  });

  it('blocks Assign and Reclaim behind DestructiveConfirmModal until explicitly confirmed', async () => {
    const { fetchMock, calls } = createBaseFetchMock();
    global.fetch = fetchMock as unknown as typeof fetch;

    const user = userEvent.setup();
    renderTapesPage(createMemoryStorage());

    await waitFor(() => {
      expect(screen.getByText('T00001L8')).toBeInTheDocument();
      expect(screen.getByText('T00002L8')).toBeInTheDocument();
    });

    // --- Assign unassigned tape T00001L8 ---
    const unassignedRow = screen.getByText('T00001L8').closest('tr')!;
    await user.click(within(unassignedRow).getByRole('button', { name: /入\s*池/ }));

    const assignDrawer = await screen.findByRole('dialog');
    // Submit opens destructive confirm modal (no POST yet)
    await user.click(within(assignDrawer).getByRole('button', { name: '下一步：高危确认' }));

    const confirmBtn = await screen.findByRole('button', { name: '确认执行' });
    expect(confirmBtn).toBeDisabled();
    expect(calls.filter((c) => c.method === 'POST')).toHaveLength(0);

    // Acknowledge risk -> confirm enabled -> submits POST /tapes/T00001L8/assign with confirm_format:true
    await user.click(screen.getByRole('checkbox', { name: /我已充分了解上述不可逆影响/ }));
    expect(confirmBtn).toBeEnabled();
    await user.click(confirmBtn);

    await waitFor(() => {
      const assignCall = calls.find(
        (c) =>
          c.method === 'POST' && c.url === `/api/libraries/${SERIAL}/admin/tapes/T00001L8/assign`,
      );
      expect(assignCall).toBeDefined();
      expect(assignCall!.body).toContain('"confirm_format":true');
      expect(assignCall!.body).toContain(`"pool":"${POOL_ID}"`);
      expect(assignCall!.body).toContain('"kind":"media-assign"');
    });

    // --- Reclaim pooled tape T00002L8 (requires typing barcode!) ---
    const pooledRow = screen.getByText('T00002L8').closest('tr')!;
    await user.click(within(pooledRow).getByRole('button', { name: /回\s*收/ }));

    const reclaimDrawer = await screen.findByRole('dialog');
    await user.click(within(reclaimDrawer).getByRole('button', { name: '下一步：高危确认' }));

    const reclaimConfirmBtn = await screen.findByRole('button', { name: '确认执行' });
    expect(reclaimConfirmBtn).toBeDisabled();

    // Check acknowledgment alone is NOT enough without typed barcode
    await user.click(screen.getByRole('checkbox', { name: /我已充分了解上述不可逆影响/ }));
    expect(reclaimConfirmBtn).toBeDisabled();

    // Wrong barcode still disabled
    const targetInput = screen.getByPlaceholderText(/请输入 T00002L8 以确认/);
    await user.type(targetInput, 'WRONG');
    expect(reclaimConfirmBtn).toBeDisabled();
    expect(calls.filter((c) => c.url.endsWith('/reclaim'))).toHaveLength(0);

    // Exact barcode enables confirm
    await user.clear(targetInput);
    await user.type(targetInput, 'T00002L8');
    expect(reclaimConfirmBtn).toBeEnabled();
    await user.click(reclaimConfirmBtn);

    await waitFor(() => {
      const reclaimCall = calls.find(
        (c) =>
          c.method === 'POST' &&
          c.url === `/api/libraries/${SERIAL}/admin/pools/${POOL_ID}/tapes/T00002L8/reclaim`,
      );
      expect(reclaimCall).toBeDefined();
      expect(reclaimCall!.body).toContain('"confirm_format":true');
      expect(reclaimCall!.body).toContain('"kind":"media-reclaim"');
      expect(reclaimCall!.body).toContain(`"revision":3`);
    });
  });

  it('persists Pending Intent on network failure and displays verbatim backend 405 error', async () => {
    const storage = createMemoryStorage();
    let failMode: 'network' | 'readonly' = 'network';
    const { fetchMock } = createBaseFetchMock({
      onWrite: async () => {
        if (failMode === 'network') {
          throw new TypeError('Failed to fetch');
        }
        return jsonResponse(405, { error: 'read_only', detail: '当前节点为只读节点' });
      },
    });
    global.fetch = fetchMock as unknown as typeof fetch;

    const user = userEvent.setup();
    renderTapesPage(storage);

    await waitFor(() => {
      expect(screen.getByText('T00002L8')).toBeInTheDocument();
    });

    // Trigger Offline on pooled tape -> network error -> saved to Pending Intents in Storage
    const pooledRow = screen.getByText('T00002L8').closest('tr')!;
    await user.click(within(pooledRow).getByRole('button', { name: /下\s*线/ }));
    const offlineDrawer = await screen.findByRole('dialog');
    await user.click(within(offlineDrawer).getByRole('button', { name: '提交下线' }));

    await waitFor(() => {
      const raw = storage.getItem(PENDING_INTENTS_STORAGE_KEY);
      expect(raw).not.toBeNull();
      const intents = JSON.parse(raw!);
      expect(intents).toHaveLength(1);
      expect(intents[0].status).toBe('result_unknown');
      expect(intents[0].path).toBe(`/libraries/${SERIAL}/admin/pools/${POOL_ID}/tapes/T00002L8/offline`);
      expect(intents[0].body).toContain('"patch":{"online":false}');
    });

    // Now test 405 read_only error passthrough on Validate
    failMode = 'readonly';
    await user.click(within(pooledRow).getByRole('button', { name: /校\s*验/ }));
    await waitFor(() => {
      expect(screen.getByText(/read_only/)).toBeInTheDocument();
    });
  });

  it('locks targetPool to currentPool for pooled tape re-assign and blocks pooled mutations when revision is missing', async () => {
    const { fetchMock, calls } = createBaseFetchMock();
    global.fetch = jest.fn(async (url: string, init?: RequestInit) => {
      if (url.startsWith(`/api/libraries/${SERIAL}/admin/tapes?`)) {
        return jsonResponse(200, {
          version: 1,
          library_serial: SERIAL,
          namespace: NS,
          items: [
            {
              barcode: 'T00009L8',
              pool_id: POOL_ID,
              pool_name: 'pool-alpha',
              volume_uuid: '77777777-7777-4777-8777-777777777777',
              status: 'ok',
              state: 'appendable',
              online: true,
              // Intentionally omit assignment.revision to verify no fabricated revision=1
            },
          ],
          next: null,
        });
      }
      return fetchMock(url, init);
    }) as unknown as typeof fetch;

    const user = userEvent.setup();
    renderTapesPage(createMemoryStorage());

    await waitFor(() => {
      expect(screen.getByText('T00009L8')).toBeInTheDocument();
    });

    // Clicking Validate on pooled tape without revision must block submission with error
    const row = screen.getByText('T00009L8').closest('tr')!;
    await user.click(within(row).getByRole('button', { name: /校\s*验/ }));
    await waitFor(() => {
      expect(screen.getByText(/有效修订号/)).toBeInTheDocument();
    });
    expect(calls.filter((c) => c.method === 'POST')).toHaveLength(0);

    // Open Assign via More dropdown -> targetPool selector must be disabled and hint visible
    await user.click(within(row).getByRole('button', { name: /更\s*多/ }));
    await user.click(await screen.findByText('重新分配/格式化 (Assign)'));

    const drawer = await screen.findByRole('dialog');
    expect(within(drawer).getByText(/已锁定为当前所属存储池/)).toBeInTheDocument();
    expect(within(drawer).getByRole('combobox')).toBeDisabled();
  });

  it('disables write and destructive buttons when cluster is in read-only mode', async () => {
    const { fetchMock } = createBaseFetchMock();
    global.fetch = jest.fn(async (url: string, init?: RequestInit) => {
      if (url === '/api/readyz') {
        return jsonResponse(200, { ready: true, mode: 'fdb-readonly' });
      }
      return fetchMock(url, init);
    }) as unknown as typeof fetch;

    renderTapesPage(createMemoryStorage());

    await waitFor(() => {
      expect(screen.getByText('T00001L8')).toBeInTheDocument();
      expect(screen.getByText('T00002L8')).toBeInTheDocument();
    });

    const unassignedRow = screen.getByText('T00001L8').closest('tr')!;
    expect(within(unassignedRow).getByRole('button', { name: /移\s*动/ })).toBeDisabled();
    expect(within(unassignedRow).getByRole('button', { name: /入\s*池/ })).toBeDisabled();

    const pooledRow = screen.getByText('T00002L8').closest('tr')!;
    expect(within(pooledRow).getByRole('button', { name: /下\s*线/ })).toBeDisabled();
    expect(within(pooledRow).getByRole('button', { name: /回\s*收/ })).toBeDisabled();
  });
});
