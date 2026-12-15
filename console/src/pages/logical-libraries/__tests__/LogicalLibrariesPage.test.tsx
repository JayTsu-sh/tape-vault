import React from 'react';
import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { LibraryProvider, useLibraryContext } from '@/context/LibraryContext';
import { TaskTrackerProvider } from '@/context/TaskTrackerContext';
import { loadPendingIntents } from '@/services/pendingIntents';
import LogicalLibrariesPage from '../index';

function createMemoryStorage(): Storage {
  const store = new Map<string, string>();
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

const NS_A = '11111111-1111-4111-8111-111111111111';
const NS_B = '99999999-9999-4999-8999-999999999999';
const LL_ID_A1 = '22222222-2222-4222-8222-222222222222';

const LIST_FIXTURE_A = {
  version: 1,
  library_serial: 'LIB-A',
  namespace: NS_A,
  inventory_state: 'current',
  inventory_collected_at: '2026-12-15T04:00:00Z',
  items: [
    {
      version: 1,
      id: LL_ID_A1,
      name: 'A1',
      revision: 3,
      pool_count: 0,
      resources: {
        drives: ['D1'],
        storage_slots: [1001, 1002],
        ie_slots: [],
      },
      reconciliation: null,
    },
  ],
  inventory: {
    owner: 1,
    round: 7,
    observed_at: '2026-12-15T04:00:00Z',
  },
  unallocated_resources: {
    drives: ['D2', 'D3'],
    storage_slots: [1003, 1004],
    ie_slots: [16, 17],
  },
};

const TestControls: React.FC = () => {
  const { selectLibrary, sharedIeDrawer, closeSharedIeDrawer } = useLibraryContext();
  return (
    <div>
      <button type="button" onClick={() => selectLibrary('LIB-A')}>
        select-LIB-A
      </button>
      <button type="button" onClick={() => selectLibrary('LIB-B')}>
        select-LIB-B
      </button>
      {sharedIeDrawer.open && (
        <div data-testid="mock-shared-ie-drawer">
          <span>shared-ie:{sharedIeDrawer.librarySerial}</span>
          <button type="button" onClick={() => closeSharedIeDrawer()}>
            close-shared-ie
          </button>
        </div>
      )}
    </div>
  );
};

function makeBaseBootstrapHandler(
  customHandler: (
    url: string,
    init?: RequestInit,
  ) => Promise<ReturnType<typeof jsonResponse> | null> | ReturnType<typeof jsonResponse> | null,
  options?: { libAInventoryState?: 'current' | 'stale' | 'uncollected' },
) {
  return jest.fn(async (url: string, init?: RequestInit) => {
    const custom = await customHandler(url, init);
    if (custom) {
      return custom;
    }
    if (url === '/api/admin/libraries') {
      return jsonResponse(200, {
        version: 1,
        items: [
          {
            library_serial: 'LIB-A',
            name: '库 A',
            logical_partitioning_enabled: true,
            inventory_state: options?.libAInventoryState ?? 'current',
            inventory_collected_at: '2026-12-15T04:00:00Z',
            num_of_drives: 3,
            num_of_slots: 4,
            num_of_ieslots: 2,
          },
          {
            library_serial: 'LIB-B',
            name: '库 B',
            logical_partitioning_enabled: false,
            inventory_state: 'current',
            inventory_collected_at: '2026-12-15T04:00:00Z',
            num_of_drives: 1,
            num_of_slots: 2,
            num_of_ieslots: 1,
          },
        ],
      });
    }
    if (url === '/api/libraries/LIB-A/admin/context') {
      return jsonResponse(200, {
        version: 1,
        library_serial: 'LIB-A',
        namespace: NS_A,
        window: { first_retained: 1, accepting: 3 },
      });
    }
    if (url === '/api/libraries/LIB-B/admin/context') {
      return jsonResponse(200, {
        version: 1,
        library_serial: 'LIB-B',
        namespace: NS_B,
        window: { first_retained: 1, accepting: 2 },
      });
    }
    throw new Error(`Unexpected fetch: ${init?.method ?? 'GET'} ${url}`);
  });
}

function renderPage(options?: { storage?: Storage; onNavigate?: (path: string) => void }) {
  return render(
    <LibraryProvider onNavigate={options?.onNavigate}>
      <TaskTrackerProvider storage={options?.storage}>
        <TestControls />
        <LogicalLibrariesPage />
      </TaskTrackerProvider>
    </LibraryProvider>,
  );
}

describe('LogicalLibrariesPage (P03)', () => {
  const originalFetch = global.fetch;

  afterEach(() => {
    global.fetch = originalFetch;
    jest.restoreAllMocks();
  });

  it('renders ALL_LIBRARIES list and detail drawer without I/E allocation or node/owner fields (AC01, AC13)', async () => {
    global.fetch = makeBaseBootstrapHandler((url, init) => {
      if (url === '/api/libraries/LIB-A/admin/logical-libraries' && (init?.method ?? 'GET') === 'GET') {
        return jsonResponse(200, LIST_FIXTURE_A);
      }
      if (
        url === `/api/libraries/LIB-A/admin/logical-libraries/${LL_ID_A1}` &&
        (init?.method ?? 'GET') === 'GET'
      ) {
        return jsonResponse(200, {
          version: 1,
          library_serial: 'LIB-A',
          namespace: NS_A,
          logical_library: LIST_FIXTURE_A.items[0],
          inventory: { owner: 1, round: 7, observed_at: '2026-12-15T04:00:00Z' },
          reconciliation: null,
        });
      }
      return null;
    }) as unknown as typeof fetch;

    const user = userEvent.setup();
    renderPage();

    expect(await screen.findByText('A1')).toBeInTheDocument();
    expect(screen.getByText('未分配驱动器')).toBeInTheDocument();
    expect(screen.getByText('未分配存储槽')).toBeInTheDocument();
    // AC13: NO I/E allocation card or table column
    expect(screen.queryByText('未分配 I/E 槽')).not.toBeInTheDocument();
    expect(screen.queryByText('I/E 槽')).not.toBeInTheDocument();
    expect(screen.getByText('进出口由本物理带库内的所有逻辑带库共用，无需分配。')).toBeInTheDocument();

    // Open detail drawer
    await user.click(screen.getByRole('button', { name: '详情' }));
    const drawer = await screen.findByRole('dialog');
    expect(within(drawer).getByText('逻辑带库详情')).toBeInTheDocument();
    await waitFor(() => {
      expect(within(drawer).getByText(LL_ID_A1)).toBeInTheDocument();
    });

    // AC01 & AC13: detail drawer has drives & storage slots only, zero node/owner/I/E allocation
    expect(within(drawer).getByText(/已分配驱动器/)).toBeInTheDocument();
    expect(within(drawer).getByText(/已分配存储槽/)).toBeInTheDocument();
    expect(within(drawer).queryByText(/已分配 I\/E 槽/)).not.toBeInTheDocument();
    expect(within(drawer).queryByText(/观测节点/)).not.toBeInTheDocument();
    expect(within(drawer).queryByText(/Node 1/)).not.toBeInTheDocument();
    expect(within(drawer).queryByText(/目录命名空间/)).not.toBeInTheDocument();
    expect(within(drawer).getByRole('button', { name: '查看共享进出口' })).toBeInTheDocument();
  });

  it('4-step create wizard preserves form state across Shared I/E drawer open/close and submits ie_slots: [] (AC13, AC16)', async () => {
    const storage = createMemoryStorage();
    const postBodies: string[] = [];

    global.fetch = makeBaseBootstrapHandler(async (url, init) => {
      if (url === '/api/libraries/LIB-A/admin/logical-libraries' && (init?.method ?? 'GET') === 'GET') {
        return jsonResponse(200, LIST_FIXTURE_A);
      }
      if (url === '/api/libraries/LIB-A/admin/logical-libraries' && init?.method === 'POST') {
        postBodies.push(String(init.body ?? ''));
        throw new TypeError('Failed to fetch');
      }
      return null;
    }) as unknown as typeof fetch;

    const user = userEvent.setup();
    renderPage({ storage });

    expect(await screen.findByText('A1')).toBeInTheDocument();

    // Open 4-step create wizard
    await user.click(screen.getByRole('button', { name: /新建逻辑带库/ }));
    const drawer = await screen.findByRole('dialog');

    // Step 1: physical library & name
    const nameInput = within(drawer).getByLabelText('逻辑带库名称');
    await user.type(nameInput, 'A2');
    await user.click(within(drawer).getByRole('button', { name: '下一步' }));

    // Step 2: select drives
    expect(within(drawer).getByText('D2')).toBeInTheDocument();
    await user.click(within(drawer).getByLabelText('D2'));
    await user.click(within(drawer).getByRole('button', { name: '下一步' }));

    // Step 3: select storage slots + open & close Shared I/E drawer (AC16!)
    expect(within(drawer).getByText(/进出口由本物理带库内的所有逻辑带库共用，无需分配/)).toBeInTheDocument();
    await user.click(within(drawer).getByLabelText(/存储槽\s*1003/));

    // Open Shared I/E side drawer
    await user.click(within(drawer).getByRole('button', { name: '查看共享进出口' }));
    expect(await screen.findByTestId('mock-shared-ie-drawer')).toHaveTextContent('shared-ie:LIB-A');

    // Close Shared I/E side drawer
    await user.click(screen.getByRole('button', { name: 'close-shared-ie' }));
    await waitFor(() => {
      expect(screen.queryByTestId('mock-shared-ie-drawer')).not.toBeInTheDocument();
    });

    // Verify slot selection is still checked after closing Shared I/E drawer
    expect(within(drawer).getByLabelText(/存储槽\s*1003/)).toBeChecked();

    // Step 4: review & submit (ZERO I/E items)
    await user.click(within(drawer).getByRole('button', { name: '下一步' }));
    expect(within(drawer).getByText('核对创建信息')).toBeInTheDocument();
    expect(within(drawer).getByText('A2')).toBeInTheDocument();
    expect(within(drawer).getByText('D2')).toBeInTheDocument();
    expect(within(drawer).getByText('1003')).toBeInTheDocument();
    expect(within(drawer).queryByText(/I\/E/)).not.toBeInTheDocument();

    // Submit
    await user.click(within(drawer).getByRole('button', { name: '提交创建' }));

    await waitFor(() => {
      expect(postBodies).toHaveLength(1);
    });

    const parsed = JSON.parse(postBodies[0]) as {
      id: string;
      name: string;
      resources: { drives: string[]; storage_slots: number[]; ie_slots: number[] };
      version: number;
    };
    expect(parsed.name).toBe('A2');
    expect(parsed.resources).toEqual({
      drives: ['D2'],
      storage_slots: [1003],
      ie_slots: [],
    });

    // Pending intent persisted with the exact same UUID
    const intents = loadPendingIntents(storage);
    expect(intents).toHaveLength(1);
    expect(intents[0].operation).toBe(parsed.id);
  });

  it('blocks resource changes when inventory is stale and links to /libraries (AC05)', async () => {
    const navigated: string[] = [];
    global.fetch = makeBaseBootstrapHandler(
      (url, init) => {
        if (
          url === '/api/libraries/LIB-A/admin/logical-libraries' &&
          (init?.method ?? 'GET') === 'GET'
        ) {
          return jsonResponse(200, {
            ...LIST_FIXTURE_A,
            inventory_state: 'stale',
          });
        }
        return null;
      },
      { libAInventoryState: 'stale' },
    ) as unknown as typeof fetch;

    const user = userEvent.setup();
    renderPage({ onNavigate: (p) => navigated.push(p) });

    expect(await screen.findByText('A1')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: '编辑' }));
    const drawer = await screen.findByRole('dialog');

    expect(within(drawer).getByText('库存已过期，暂时无法调整资源')).toBeInTheDocument();
    // Drive & slot checkboxes are disabled when inventory is stale
    expect(within(drawer).getByLabelText('D2')).toBeDisabled();
    expect(within(drawer).getByLabelText(/存储槽\s*1003/)).toBeDisabled();

    await user.click(within(drawer).getByRole('button', { name: '查看盘点结果' }));
    expect(navigated).toContain('/libraries');
  });

  it('preserves user selections on 409 conflict during edit and shows diff without I/E (AC05, AC13)', async () => {
    let patchCount = 0;

    global.fetch = makeBaseBootstrapHandler((url, init) => {
      if (url === '/api/libraries/LIB-A/admin/logical-libraries' && (init?.method ?? 'GET') === 'GET') {
        return jsonResponse(200, LIST_FIXTURE_A);
      }
      if (
        url === `/api/libraries/LIB-A/admin/logical-libraries/${LL_ID_A1}` &&
        init?.method === 'PATCH'
      ) {
        patchCount += 1;
        return jsonResponse(409, {
          error: 'logical_library_conflict',
          detail: '逻辑带库修订号冲突',
        });
      }
      return null;
    }) as unknown as typeof fetch;

    const user = userEvent.setup();
    renderPage();

    expect(await screen.findByText('A1')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: '编辑' }));
    const drawer = await screen.findByRole('dialog');

    const nameInput = within(drawer).getByLabelText('逻辑带库名称');
    await user.clear(nameInput);
    await user.type(nameInput, 'A1-renamed');
    await user.click(within(drawer).getByLabelText('D2'));

    // Diff preview shows name & drive addition, zero I/E
    expect(within(drawer).getByText('变更差异预览')).toBeInTheDocument();
    expect(within(drawer).queryByText(/新增 I\/E/)).not.toBeInTheDocument();

    await user.click(within(drawer).getByRole('button', { name: '保存变更' }));

    await waitFor(() => {
      expect(patchCount).toBe(1);
    });

    // AC05: displays conflict banner AND preserves user's selections
    expect(await within(drawer).findByText('资源占用情况已更新，请重新核对所选资源')).toBeInTheDocument();
    expect(within(drawer).getByLabelText('逻辑带库名称')).toHaveValue('A1-renamed');
    expect(within(drawer).getByLabelText('D2')).toBeChecked();
  });

  it('shows partitioning-disabled banner for library B with direct button to /pools (AC05)', async () => {
    const navigated: string[] = [];
    global.fetch = makeBaseBootstrapHandler((url, init) => {
      if (url === '/api/libraries/LIB-A/admin/logical-libraries' && (init?.method ?? 'GET') === 'GET') {
        return jsonResponse(200, LIST_FIXTURE_A);
      }
      return null;
    }) as unknown as typeof fetch;

    const user = userEvent.setup();
    renderPage({ onNavigate: (p) => navigated.push(p) });

    expect(await screen.findByText('A1')).toBeInTheDocument();

    // Switch to Library B (logical_partitioning_enabled === false)
    await user.click(screen.getByRole('button', { name: 'select-LIB-B' }));

    const goPoolsBtn = await screen.findByRole('button', { name: '前往该物理库的普通磁带池' });
    expect(screen.getAllByText('当前物理带库未启用逻辑划分').length).toBeGreaterThanOrEqual(1);
    await user.click(goPoolsBtn);
    expect(navigated).toContain('/pools');
  });
});
