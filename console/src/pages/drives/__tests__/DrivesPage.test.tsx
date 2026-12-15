import React from 'react';
import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { LibraryProvider, useLibraryContext } from '@/context/LibraryContext';
import { TaskTrackerProvider, useTaskTracker } from '@/context/TaskTrackerContext';
import { PENDING_INTENTS_STORAGE_KEY } from '@/services/pendingIntents';
import type { PendingIntent } from '@/services/pendingIntents';
import { encodeBase64UrlNoPad } from '@/services/drivesApi';
import DrivesPage from '../index';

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
const LL1 = '33333333-3333-4333-8333-333333333333';
const VOL1 = '44444444-4444-4444-8444-444444444444';

const LibrarySwitcherHelper: React.FC = () => {
  const { selectLibrary } = useLibraryContext();
  return (
    <button type="button" onClick={() => selectLibrary('LIB02')}>
      switch-to-LIB02
    </button>
  );
};

const ActiveCountHelper: React.FC = () => {
  const { activeCount, pendingCount } = useTaskTracker();
  return (
    <div>
      <span data-testid="active-task-count">{activeCount}</span>
      <span data-testid="pending-intent-count">{pendingCount}</span>
    </div>
  );
};

interface MockServerOptions {
  onPolicyPost?: (url: string, init?: RequestInit) => Promise<ReturnType<typeof jsonResponse>>;
  onDrivesGet?: (url: string, init?: RequestInit) => void;
}

function installMockServer(options: MockServerOptions = {}) {
  const drv1Encoded = encodeBase64UrlNoPad('DRV1');
  const drv2Encoded = encodeBase64UrlNoPad('DRV2');
  const drv9Encoded = encodeBase64UrlNoPad('DRV9');

  const fetchMock = jest.fn(async (url: string, init?: RequestInit) => {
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
          { library_serial: 'LIB01', num_of_drives: 2 },
          { library_serial: 'LIB02', num_of_drives: 1 },
        ],
      });
    }
    if (url === '/api/libraries/LIB01/admin/context') {
      return jsonResponse(200, {
        version: 1,
        library_serial: 'LIB01',
        namespace: NS1,
        window: { first_retained: 1, accepting: 3 },
      });
    }
    if (url === '/api/libraries/LIB02/admin/context') {
      return jsonResponse(200, {
        version: 1,
        library_serial: 'LIB02',
        namespace: NS2,
        window: { first_retained: 1, accepting: 7 },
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
            id: LL1,
            name: 'll-prod',
            revision: 1,
            resources: { drives: ['DRV1'], storage_slots: [1001], ie_slots: [16] },
          },
        ],
      });
    }
    if (url === '/api/libraries/LIB02/admin/logical-libraries') {
      return jsonResponse(200, {
        version: 1,
        library_serial: 'LIB02',
        namespace: NS2,
        items: [],
      });
    }
    if (url === '/api/libraries/LIB01/admin/drives') {
      options.onDrivesGet?.(url, init);
      return jsonResponse(200, {
        version: 1,
        library_serial: 'LIB01',
        namespace: NS1,
        items: [
          {
            serial: 'DRV1',
            owner: 1,
            owner_epoch: 5,
            state: 'ready',
            volume: VOL1,
            barcode: 'T00001L8',
            recall: null,
          },
          {
            serial: 'DRV2',
            owner: 2,
            owner_epoch: 5,
            state: 'unavailable',
            volume: null,
            recall: null,
          },
        ],
      });
    }
    if (url === '/api/libraries/LIB01/admin/drives/DRV1') {
      return jsonResponse(200, {
        version: 1,
        library_serial: 'LIB01',
        namespace: NS1,
        item: {
          serial: 'DRV1',
          owner: 1,
          owner_epoch: 5,
          state: 'ready',
          volume: VOL1,
          barcode: 'T00001L8',
          recall: null,
        },
      });
    }
    if (url === '/api/libraries/LIB02/admin/drives') {
      options.onDrivesGet?.(url, init);
      return jsonResponse(200, {
        version: 1,
        library_serial: 'LIB02',
        namespace: NS2,
        items: [
          {
            serial: 'DRV9',
            owner: 3,
            owner_epoch: 2,
            state: 'idle',
            volume: null,
            recall: null,
          },
        ],
      });
    }
    if (url === `/api/libraries/LIB01/admin/policy?kind=drive&target=${drv1Encoded}`) {
      return jsonResponse(200, {
        library_serial: 'LIB01',
        namespace: NS1,
        kind: 'drive',
        target: 'DRV1',
        policy: { revision: 2, enabled: true, role: 'mr' },
      });
    }
    if (url === `/api/libraries/LIB01/admin/policy?kind=drive&target=${drv2Encoded}`) {
      return jsonResponse(200, {
        library_serial: 'LIB01',
        namespace: NS1,
        kind: 'drive',
        target: 'DRV2',
        policy: { revision: 0, enabled: false, role: 'g' },
      });
    }
    if (url === `/api/libraries/LIB02/admin/policy?kind=drive&target=${drv9Encoded}`) {
      return jsonResponse(200, {
        library_serial: 'LIB02',
        namespace: NS2,
        kind: 'drive',
        target: 'DRV9',
        policy: { revision: 0, enabled: true, role: 'mrg' },
      });
    }
    if (url === '/api/libraries/LIB01/admin/nodes') {
      return jsonResponse(200, {
        version: 1,
        library_serial: 'LIB01',
        namespace: NS1,
        active_node: 1,
        inventory_observation: {
          observed_at: '2026-01-01T00:00:00Z',
          owner: 1,
          round: 3,
          owner_current: true,
        },
        items: [
          {
            id: 1,
            endpoint: '10.0.0.1:8080',
            reported_eligible: true,
            reported_drives: 2,
            active: true,
          },
          {
            id: 2,
            endpoint: '10.0.0.2:8080',
            reported_eligible: false,
            reported_drives: 1,
            active: false,
          },
        ],
      });
    }
    if (url === '/api/libraries/LIB01/admin/nodes/1') {
      return jsonResponse(200, {
        version: 1,
        library_serial: 'LIB01',
        namespace: NS1,
        active_node: 1,
        inventory_observation: {
          observed_at: '2026-01-01T00:00:00Z',
          owner: 1,
          round: 3,
          owner_current: true,
        },
        item: {
          id: 1,
          endpoint: '10.0.0.1:8080',
          reported_eligible: true,
          reported_drives: 2,
          active: true,
        },
      });
    }
    if (url === '/api/libraries/LIB02/admin/nodes') {
      return jsonResponse(200, {
        version: 1,
        library_serial: 'LIB02',
        namespace: NS2,
        active_node: 3,
        items: [
          {
            id: 3,
            endpoint: '10.0.0.3:8080',
            reported_eligible: true,
            reported_drives: 1,
            active: true,
          },
        ],
      });
    }
    if (url === '/api/libraries/LIB01/admin/requests' && init?.method === 'POST') {
      if (options.onPolicyPost) {
        return options.onPolicyPost(url, init);
      }
      const parsed = JSON.parse(String(init.body));
      return jsonResponse(202, {
        version: 1,
        library_serial: 'LIB01',
        namespace: NS1,
        operation: parsed.operation,
        epoch: parsed.epoch,
        request: parsed,
        fingerprint: 'f'.repeat(64),
        status: 'queued',
        created_at_millis: 1700000000000,
        completed_at_millis: null,
        owner_epoch: 0,
        result: null,
      });
    }
    return jsonResponse(404, { error: 'not_found', detail: url });
  });

  global.fetch = fetchMock as unknown as typeof fetch;
  return fetchMock;
}

describe('DrivesPage', () => {
  const originalFetch = global.fetch;

  afterEach(() => {
    global.fetch = originalFetch;
    jest.restoreAllMocks();
  });

  it('loads drives with /admin/policy hydration, supports filtering and physical library switching, and opens drive detail drawer', async () => {
    const driveHeaderLog: Array<Record<string, string>> = [];
    installMockServer({
      onDrivesGet: (_url, init) => {
        driveHeaderLog.push((init?.headers as Record<string, string>) ?? {});
      },
    });
    const storage = createMemoryStorage();
    const user = userEvent.setup();

    render(
      <LibraryProvider>
        <TaskTrackerProvider storage={storage}>
          <LibrarySwitcherHelper />
          <DrivesPage />
        </TaskTrackerProvider>
      </LibraryProvider>,
    );

    // Wait for DRV1 and DRV2 and their hydrated policies from /admin/policy
    await waitFor(() => {
      expect(screen.getByText('DRV1')).toBeInTheDocument();
      expect(screen.getByText('DRV2')).toBeInTheDocument();
    });
    expect(screen.getByText('T00001L8')).toBeInTheDocument();
    expect(screen.getByText('mr')).toBeInTheDocument();

    // Open Drive Detail Drawer for DRV1
    const drv1Row = screen.getByText('DRV1').closest('tr')!;
    await user.click(within(drv1Row).getByRole('button', { name: '详情' }));

    const drawer = await screen.findByRole('dialog');
    expect(within(drawer).getByText('DRV1')).toBeInTheDocument();
    expect(within(drawer).getByText(VOL1)).toBeInTheDocument();
    expect(within(drawer).getByText('修订版本')).toBeInTheDocument();
    expect(within(drawer).getByText('2')).toBeInTheDocument();

    // Close detail drawer
    await user.click(within(drawer).getByRole('button', { name: /close/i }));

    // Search by serial
    const searchInput = screen.getByPlaceholderText('按驱动器序列号搜索');
    await user.type(searchInput, 'DRV2');
    expect(screen.queryByText('DRV1')).not.toBeInTheDocument();
    expect(screen.getByText('DRV2')).toBeInTheDocument();
    await user.clear(searchInput);
    expect(screen.getByText('DRV1')).toBeInTheDocument();

    // Filter by Logical Library -> sends x-tapers-logical-library header and filters to DRV1
    const llSelect = screen.getByRole('combobox', { name: '逻辑带库筛选' });
    await user.click(llSelect);
    const llOption = await screen.findByText('ll-prod');
    await user.click(llOption);

    await waitFor(() => {
      expect(driveHeaderLog.some((h) => h['x-tapers-logical-library'] === LL1)).toBe(true);
    });
    expect(screen.getByText('DRV1')).toBeInTheDocument();
    expect(screen.queryByText('DRV2')).not.toBeInTheDocument();

    // Switch physical library to LIB02 -> auto-refreshes drives
    await user.click(screen.getByRole('button', { name: 'switch-to-LIB02' }));
    await waitFor(() => {
      expect(screen.getByText('DRV9')).toBeInTheDocument();
    });
    expect(screen.queryByText('DRV1')).not.toBeInTheDocument();
  });

  it('submits canonical drive policy mutation via Policy Edit Drawer and tracks 202 task', async () => {
    const capturedPosts: Array<{ body: string; headers: Record<string, string> }> = [];
    installMockServer({
      onPolicyPost: async (_url, init) => {
        const body = String(init?.body ?? '');
        capturedPosts.push({
          body,
          headers: (init?.headers as Record<string, string>) ?? {},
        });
        const parsed = JSON.parse(body);
        return jsonResponse(202, {
          version: 1,
          library_serial: 'LIB01',
          namespace: NS1,
          operation: parsed.operation,
          epoch: parsed.epoch,
          request: parsed,
          fingerprint: 'f'.repeat(64),
          status: 'queued',
          created_at_millis: 1700000000000,
          completed_at_millis: null,
          owner_epoch: 0,
          result: null,
        });
      },
    });
    const storage = createMemoryStorage();
    const user = userEvent.setup();

    render(
      <LibraryProvider>
        <TaskTrackerProvider storage={storage}>
          <ActiveCountHelper />
          <DrivesPage />
        </TaskTrackerProvider>
      </LibraryProvider>,
    );

    await waitFor(() => {
      expect(screen.getByText('DRV1')).toBeInTheDocument();
    });

    const drv1Row = screen.getByText('DRV1').closest('tr')!;
    await user.click(within(drv1Row).getByRole('button', { name: '编辑策略' }));

    const drawer = await screen.findByRole('dialog');
    // Toggle enabled switch off, add 'g' role so role becomes 'mrg'
    const enabledSwitch = within(drawer).getByRole('switch');
    await user.click(enabledSwitch);
    const gCheckbox = within(drawer).getByRole('checkbox', { name: /维护/ });
    await user.click(gCheckbox);

    await user.click(within(drawer).getByRole('button', { name: /提交策略变更/ }));

    await waitFor(() => {
      expect(capturedPosts).toHaveLength(1);
    });

    const sent = capturedPosts[0];
    expect(sent.headers['x-tapers-catalog-namespace']).toBe(NS1);
    const parsed = JSON.parse(sent.body);
    expect(parsed).toEqual({
      version: 1,
      library: 'LIB01',
      namespace: NS1,
      epoch: 3,
      operation: expect.any(String),
      change: {
        kind: 'drive',
        serial: 'DRV1',
        revision: 2,
        patch: {
          enabled: false,
          role: 'mrg',
        },
      },
    });
    // Canonical JSON: keys sorted lexicographically, compact
    expect(sent.body).toBe(
      `{"change":{"kind":"drive","patch":{"enabled":false,"role":"mrg"},"revision":2,"serial":"DRV1"},"epoch":3,"library":"LIB01","namespace":"${NS1}","operation":"${parsed.operation}","version":1}`,
    );

    // 202 task is tracked by TaskTrackerProvider
    await waitFor(() => {
      expect(screen.getByTestId('active-task-count')).toHaveTextContent('1');
    });
  });

  it('closes drawer and persists Pending Intent on network failure, and displays verbatim backend error + disables writes on 405 read-only', async () => {
    let attempt = 0;
    installMockServer({
      onPolicyPost: async () => {
        attempt += 1;
        if (attempt === 1) {
          throw new Error('Failed to fetch');
        }
        return jsonResponse(405, { error: '请求写入需要 FDB writer' });
      },
    });
    const storage = createMemoryStorage();
    const user = userEvent.setup();

    render(
      <LibraryProvider>
        <TaskTrackerProvider storage={storage}>
          <ActiveCountHelper />
          <DrivesPage />
        </TaskTrackerProvider>
      </LibraryProvider>,
    );

    await waitFor(() => {
      expect(screen.getByText('DRV1')).toBeInTheDocument();
    });

    // Attempt 1: network disconnect -> persists Pending Intent AND closes drawer to prevent duplicate UUID submission
    const drv1Row = screen.getByText('DRV1').closest('tr')!;
    await user.click(within(drv1Row).getByRole('button', { name: '编辑策略' }));
    const drawer1 = await screen.findByRole('dialog');
    await user.click(within(drawer1).getByRole('button', { name: /提交策略变更/ }));

    await waitFor(() => {
      expect(screen.getByTestId('pending-intent-count')).toHaveTextContent('1');
      expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
    });
    expect(screen.getByText(/驱动器策略提交结果未知/)).toBeInTheDocument();

    const stored = JSON.parse(storage.getItem(PENDING_INTENTS_STORAGE_KEY) || '[]') as PendingIntent[];
    expect(stored).toHaveLength(1);
    expect(stored[0].status).toBe('result_unknown');
    expect(stored[0].kind).toBe('drive');
    expect(stored[0].path).toBe('/libraries/LIB01/admin/requests');

    // Attempt 2: 405 read-only -> shows verbatim error and disables write buttons
    await user.click(within(drv1Row).getByRole('button', { name: '编辑策略' }));
    const drawer2 = await screen.findByRole('dialog');
    await user.click(within(drawer2).getByRole('button', { name: /提交策略变更/ }));
    await waitFor(() => {
      expect(within(drawer2).getByText(/请求写入需要 FDB writer/)).toBeInTheDocument();
    });
    expect(screen.getByTestId('active-task-count')).toHaveTextContent('0');
    expect(within(drawer2).getByRole('button', { name: /提交策略变更/ })).toBeDisabled();
  });

  it('marks drive policy as fetch-failed (策略读取失败) with inline warning when /admin/policy fails', async () => {
    const baseFetch = installMockServer();
    global.fetch = jest.fn(async (url: string, init?: RequestInit) => {
      if (url.includes('/admin/policy?kind=drive&target=RFJWMg')) {
        return jsonResponse(503, { error: 'policy_unavailable', detail: '策略存储不可用' });
      }
      return baseFetch(url, init);
    }) as unknown as typeof fetch;

    const storage = createMemoryStorage();
    render(
      <LibraryProvider>
        <TaskTrackerProvider storage={storage}>
          <DrivesPage />
        </TaskTrackerProvider>
      </LibraryProvider>,
    );

    await waitFor(() => {
      expect(screen.getByText('DRV1')).toBeInTheDocument();
      expect(screen.getByText('DRV2')).toBeInTheDocument();
    });

    expect(screen.getByText('部分驱动器策略读取失败')).toBeInTheDocument();
    const drv2Row = screen.getByText('DRV2').closest('tr')!;
    expect(within(drv2Row).getAllByText('策略读取失败').length).toBeGreaterThanOrEqual(1);
  });

  it('switches to Cluster Nodes tab and displays node details in right-side drawer', async () => {
    installMockServer();
    const storage = createMemoryStorage();
    const user = userEvent.setup();

    render(
      <LibraryProvider>
        <TaskTrackerProvider storage={storage}>
          <DrivesPage />
        </TaskTrackerProvider>
      </LibraryProvider>,
    );

    await waitFor(() => {
      expect(screen.getByText('DRV1')).toBeInTheDocument();
    });

    await user.click(screen.getByRole('tab', { name: /集群节点/ }));

    await waitFor(() => {
      expect(screen.getByText('10.0.0.1:8080')).toBeInTheDocument();
      expect(screen.getByText('10.0.0.2:8080')).toBeInTheDocument();
    });

    const node1Row = screen.getByText('10.0.0.1:8080').closest('tr')!;
    await user.click(within(node1Row).getByRole('button', { name: '详情' }));

    const drawer = await screen.findByRole('dialog');
    expect(within(drawer).getByText('10.0.0.1:8080')).toBeInTheDocument();
    expect(within(drawer).getByText('活跃节点')).toBeInTheDocument();
  });

  it('blocks empty role submission and displays verbatim errors on 409 namespace conflict and 429 queue full', async () => {
    let attempt = 0;
    installMockServer({
      onPolicyPost: async () => {
        attempt += 1;
        if (attempt === 1) {
          return jsonResponse(409, {
            error: 'namespace_changed',
            detail: '目录命名空间缺失、重复或已改变；请核对原请求',
          });
        }
        return jsonResponse(429, {
          error: 'queue_full',
          detail: '管理任务队列已满（最多 100 个）',
          retryable: true,
        });
      },
    });
    const storage = createMemoryStorage();
    const user = userEvent.setup();

    render(
      <LibraryProvider>
        <TaskTrackerProvider storage={storage}>
          <ActiveCountHelper />
          <DrivesPage />
        </TaskTrackerProvider>
      </LibraryProvider>,
    );

    await waitFor(() => {
      expect(screen.getByText('DRV2')).toBeInTheDocument();
    });

    const drv2Row = screen.getByText('DRV2').closest('tr')!;
    await user.click(within(drv2Row).getByRole('button', { name: '编辑策略' }));
    const drawer = await screen.findByRole('dialog');

    // DRV2 starts with role 'g'; uncheck 'g' -> submit button disabled & validation shown
    const gCheckbox = within(drawer).getByRole('checkbox', { name: /维护/ });
    await user.click(gCheckbox);
    expect(within(drawer).getByText(/须至少选择一个角色/)).toBeInTheDocument();
    expect(within(drawer).getByRole('button', { name: /提交策略变更/ })).toBeDisabled();

    // Re-check 'g' -> submit button enabled
    await user.click(gCheckbox);
    expect(within(drawer).getByRole('button', { name: /提交策略变更/ })).toBeEnabled();

    // 409 namespace conflict
    await user.click(within(drawer).getByRole('button', { name: /提交策略变更/ }));
    await waitFor(() => {
      expect(within(drawer).getByText(/目录命名空间缺失、重复或已改变/)).toBeInTheDocument();
    });
    expect(screen.getByTestId('active-task-count')).toHaveTextContent('0');

    // 429 queue full
    await user.click(within(drawer).getByRole('button', { name: /提交策略变更/ }));
    await waitFor(() => {
      expect(within(drawer).getByText(/管理任务队列已满/)).toBeInTheDocument();
    });
    expect(screen.getByTestId('active-task-count')).toHaveTextContent('0');
  });
});
