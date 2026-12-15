import React from 'react';
import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { LibraryProvider } from '@/context/LibraryContext';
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

const NS = '11111111-1111-4111-8111-111111111111';
const LL_ID_1 = '22222222-2222-4222-8222-222222222222';
const OP_LOOKUP = '55555555-5555-4555-8555-555555555555';

function makeBaseBootstrapHandler(
  customHandler: (
    url: string,
    init?: RequestInit,
  ) => Promise<ReturnType<typeof jsonResponse> | null> | ReturnType<typeof jsonResponse> | null,
) {
  return jest.fn(async (url: string, init?: RequestInit) => {
    const custom = await customHandler(url, init);
    if (custom) {
      return custom;
    }
    if (url === '/api/cluster') {
      return jsonResponse(200, {
        id: 1,
        role: 'Leader',
        leader: 1,
        term: 2,
        applied_index: 10,
        default_library: 'LIB01',
        libraries: [],
      });
    }
    if (url === '/api/readyz') {
      return jsonResponse(200, { ready: true, mode: 'fdb-owner-writable' });
    }
    if (url === '/api/admin/libraries') {
      return jsonResponse(200, {
        version: 1,
        items: [{ library_serial: 'LIB01', name: 'LIB01' }],
      });
    }
    if (url === '/api/libraries/LIB01/admin/context') {
      return jsonResponse(200, {
        version: 1,
        library_serial: 'LIB01',
        namespace: NS,
        window: { first_retained: 1, accepting: 3 },
      });
    }
    throw new Error(`Unexpected fetch: ${init?.method ?? 'GET'} ${url}`);
  });
}

const LIST_FIXTURE = {
  version: 1,
  library_serial: 'LIB01',
  namespace: NS,
  items: [
    {
      version: 1,
      id: LL_ID_1,
      name: 'll-prod',
      revision: 3,
      resources: {
        drives: ['DRV1'],
        storage_slots: [1001, 1002],
        ie_slots: [16],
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
    drives: ['DRV2', 'DRV3'],
    storage_slots: [1003, 1004, 1005],
    ie_slots: [17],
  },
};

function renderPage(storage?: Storage) {
  return render(
    <LibraryProvider>
      <TaskTrackerProvider storage={storage}>
        <LogicalLibrariesPage />
      </TaskTrackerProvider>
    </LibraryProvider>,
  );
}

describe('LogicalLibrariesPage', () => {
  const originalFetch = global.fetch;

  afterEach(() => {
    global.fetch = originalFetch;
    jest.restoreAllMocks();
  });

  it('renders unallocated physical resource summary cards, logical library table, and detail drawer', async () => {
    global.fetch = makeBaseBootstrapHandler((url, init) => {
      if (url === '/api/libraries/LIB01/admin/logical-libraries' && (init?.method ?? 'GET') === 'GET') {
        return jsonResponse(200, LIST_FIXTURE);
      }
      if (
        url === `/api/libraries/LIB01/admin/logical-libraries/${LL_ID_1}` &&
        (init?.method ?? 'GET') === 'GET'
      ) {
        return jsonResponse(200, {
          version: 1,
          library_serial: 'LIB01',
          namespace: NS,
          logical_library: LIST_FIXTURE.items[0],
          inventory: {
            owner: 1,
            round: 7,
            observed_at: '2026-12-15T04:00:00Z',
          },
          reconciliation: null,
        });
      }
      return null;
    }) as unknown as typeof fetch;

    const user = userEvent.setup();
    renderPage();

    // Wait for list and unallocated summary cards
    expect(await screen.findByText('ll-prod')).toBeInTheDocument();
    expect(screen.getByText('未分配驱动器')).toBeInTheDocument();
    expect(screen.getByText('未分配存储槽')).toBeInTheDocument();
    expect(screen.getByText('未分配 I/E 槽')).toBeInTheDocument();
    expect(screen.getByText('DRV2')).toBeInTheDocument();
    expect(screen.getByText('DRV3')).toBeInTheDocument();

    // Open detail drawer
    await user.click(screen.getByRole('button', { name: '详情' }));

    const drawer = await screen.findByRole('dialog');
    expect(within(drawer).getByText('逻辑带库详情')).toBeInTheDocument();
    await waitFor(() => {
      expect(within(drawer).getByText(LL_ID_1)).toBeInTheDocument();
      expect(within(drawer).getByText('DRV1')).toBeInTheDocument();
      expect(within(drawer).getByText('1001')).toBeInTheDocument();
      expect(within(drawer).getByText('1002')).toBeInTheDocument();
      expect(within(drawer).getByText('16')).toBeInTheDocument();
      expect(within(drawer).getByText('2026-12-15T04:00:00Z')).toBeInTheDocument();
    });
  });

  it('creates a logical library with fixed UUID and persists Pending Intent on network disconnect', async () => {
    const storage = createMemoryStorage();
    const postBodies: string[] = [];

    global.fetch = makeBaseBootstrapHandler(async (url, init) => {
      if (url === '/api/libraries/LIB01/admin/logical-libraries' && (init?.method ?? 'GET') === 'GET') {
        return jsonResponse(200, LIST_FIXTURE);
      }
      if (url === '/api/libraries/LIB01/admin/logical-libraries' && init?.method === 'POST') {
        postBodies.push(String(init.body ?? ''));
        throw new TypeError('Failed to fetch');
      }
      return null;
    }) as unknown as typeof fetch;

    const user = userEvent.setup();
    renderPage(storage);

    expect(await screen.findByText('ll-prod')).toBeInTheDocument();

    // Open create drawer
    await user.click(screen.getByRole('button', { name: /新建逻辑带库/ }));
    const drawer = await screen.findByRole('dialog');

    // Fill name
    const nameInput = within(drawer).getByLabelText('逻辑带库名称');
    await user.type(nameInput, 'll-archive');

    // Select an unallocated drive (DRV2)
    const driveSelect = within(drawer).getByLabelText('物理驱动器');
    await user.click(driveSelect);
    const drv2Option = await screen.findByTitle('DRV2');
    await user.click(drv2Option);

    // Submit
    await user.click(within(drawer).getByRole('button', { name: '提交创建' }));

    await waitFor(() => {
      expect(postBodies).toHaveLength(1);
    });

    const parsedBody = JSON.parse(postBodies[0]) as {
      id: string;
      name: string;
      resources: { drives: string[]; storage_slots: number[]; ie_slots: number[] };
      version: number;
    };
    expect(parsedBody.version).toBe(1);
    expect(parsedBody.name).toBe('ll-archive');
    expect(parsedBody.resources).toEqual({
      drives: ['DRV2'],
      storage_slots: [],
      ie_slots: [],
    });
    expect(parsedBody.id).toMatch(
      /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/,
    );

    // Pending intent persisted with the exact same UUID and statusPath
    const intents = loadPendingIntents(storage);
    expect(intents).toHaveLength(1);
    expect(intents[0]).toMatchObject({
      operation: parsedBody.id,
      librarySerial: 'LIB01',
      namespace: NS,
      method: 'POST',
      path: '/libraries/LIB01/admin/logical-libraries',
      statusPath: `/libraries/LIB01/admin/logical-libraries/${parsedBody.id}`,
      status: 'result_unknown',
    });
  });

  it('edits a logical library carrying current revision and surfaces 409 conflict verbatim', async () => {
    const patchCalls: { url: string; body: string }[] = [];

    global.fetch = makeBaseBootstrapHandler((url, init) => {
      if (url === '/api/libraries/LIB01/admin/logical-libraries' && (init?.method ?? 'GET') === 'GET') {
        return jsonResponse(200, LIST_FIXTURE);
      }
      if (
        url === `/api/libraries/LIB01/admin/logical-libraries/${LL_ID_1}` &&
        init?.method === 'PATCH'
      ) {
        patchCalls.push({ url, body: String(init.body ?? '') });
        return jsonResponse(409, {
          error: 'logical_library_conflict',
          detail: '逻辑带库修订号冲突：期望 revision=3，当前为 4',
        });
      }
      return null;
    }) as unknown as typeof fetch;

    const user = userEvent.setup();
    renderPage();

    expect(await screen.findByText('ll-prod')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: '编辑' }));
    const drawer = await screen.findByRole('dialog');

    const nameInput = within(drawer).getByLabelText('逻辑带库名称');
    await user.clear(nameInput);
    await user.type(nameInput, 'll-prod-renamed');

    await user.click(within(drawer).getByRole('button', { name: '保存变更' }));

    await waitFor(() => {
      expect(patchCalls).toHaveLength(1);
    });

    expect(patchCalls[0].url).toBe(`/api/libraries/LIB01/admin/logical-libraries/${LL_ID_1}`);
    const parsedPatch = JSON.parse(patchCalls[0].body) as {
      operation: string;
      revision: number;
      version: number;
      replacement: {
        name: string;
        resources: { drives: string[]; storage_slots: number[]; ie_slots: number[] };
      };
    };
    expect(parsedPatch.revision).toBe(3);
    expect(parsedPatch.version).toBe(1);
    expect(parsedPatch.replacement.name).toBe('ll-prod-renamed');
    expect(parsedPatch.replacement.resources).toEqual({
      drives: ['DRV1'],
      storage_slots: [1001, 1002],
      ie_slots: [16],
    });
    expect(parsedPatch.operation).toMatch(
      /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/,
    );

    // Conflict detail surfaced verbatim
    expect(
      await within(drawer).findByText(/逻辑带库修订号冲突：期望 revision=3，当前为 4/),
    ).toBeInTheDocument();
  });

  it('requires DestructiveConfirmModal before sending DELETE with JSON body replacement: null', async () => {
    const deleteCalls: { url: string; body: string }[] = [];

    global.fetch = makeBaseBootstrapHandler((url, init) => {
      if (url === '/api/libraries/LIB01/admin/logical-libraries' && (init?.method ?? 'GET') === 'GET') {
        return jsonResponse(200, LIST_FIXTURE);
      }
      if (
        url === `/api/libraries/LIB01/admin/logical-libraries/${LL_ID_1}` &&
        init?.method === 'DELETE'
      ) {
        deleteCalls.push({ url, body: String(init.body ?? '') });
        return jsonResponse(200, {
          version: 1,
          library_serial: 'LIB01',
          namespace: NS,
          operation: JSON.parse(String(init.body)).operation,
          deleted: true,
          logical_library: LIST_FIXTURE.items[0],
          fingerprint: 'f'.repeat(64),
        });
      }
      return null;
    }) as unknown as typeof fetch;

    const user = userEvent.setup();
    renderPage();

    expect(await screen.findByText('ll-prod')).toBeInTheDocument();

    // Click delete -> opens DestructiveConfirmModal; no DELETE sent yet
    await user.click(screen.getByRole('button', { name: '删除' }));
    const modal = await screen.findByRole('dialog');
    expect(within(modal).getByText('确认删除逻辑带库')).toBeInTheDocument();

    const confirmBtn = within(modal).getByRole('button', { name: /确\s*认\s*执\s*行/ });
    expect(confirmBtn).toBeDisabled();
    expect(deleteCalls).toHaveLength(0);

    // Fill typed target and check box
    const input = within(modal).getByPlaceholderText('请输入 ll-prod 以确认');
    await user.type(input, 'll-prod');
    await user.click(within(modal).getByRole('checkbox'));
    expect(confirmBtn).not.toBeDisabled();

    await user.click(confirmBtn);

    await waitFor(() => {
      expect(deleteCalls).toHaveLength(1);
    });

    expect(deleteCalls[0].url).toBe(`/api/libraries/LIB01/admin/logical-libraries/${LL_ID_1}`);
    const parsedDel = JSON.parse(deleteCalls[0].body) as {
      operation: string;
      replacement: null;
      revision: number;
      version: number;
    };
    expect(parsedDel.version).toBe(1);
    expect(parsedDel.revision).toBe(3);
    expect(parsedDel.replacement).toBeNull();
    expect(parsedDel.operation).toMatch(
      /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/,
    );
  });

  it('queries change receipt and activation status by operation UUID', async () => {
    global.fetch = makeBaseBootstrapHandler((url, init) => {
      if (url === '/api/libraries/LIB01/admin/logical-libraries' && (init?.method ?? 'GET') === 'GET') {
        return jsonResponse(200, LIST_FIXTURE);
      }
      if (
        url === `/api/libraries/LIB01/admin/logical-libraries/${LL_ID_1}/changes/${OP_LOOKUP}` &&
        (init?.method ?? 'GET') === 'GET'
      ) {
        return jsonResponse(200, {
          version: 1,
          library_serial: 'LIB01',
          namespace: NS,
          operation: OP_LOOKUP,
          deleted: false,
          logical_library: {
            ...LIST_FIXTURE.items[0],
            revision: 4,
          },
          fingerprint: '9'.repeat(64),
        });
      }
      if (
        url === `/api/libraries/LIB01/admin/logical-libraries/activation/${OP_LOOKUP}` &&
        (init?.method ?? 'GET') === 'GET'
      ) {
        return jsonResponse(200, {
          library_serial: 'LIB01',
          namespace: NS,
          operation: OP_LOOKUP,
          release: '66666666-6666-4666-8666-666666666666',
          status: 'enabled',
          logical_library: {
            ...LIST_FIXTURE.items[0],
            revision: 4,
          },
          plan_sha256: '8'.repeat(64),
        });
      }
      return null;
    }) as unknown as typeof fetch;

    const user = userEvent.setup();
    renderPage();

    expect(await screen.findByText('ll-prod')).toBeInTheDocument();

    // Click row-level receipt lookup button (pre-fills logical library ID)
    await user.click(screen.getByRole('button', { name: '查询回执' }));
    const drawer = await screen.findByRole('dialog');

    const opInput = within(drawer).getByLabelText('操作 UUID');
    await user.type(opInput, OP_LOOKUP);

    await user.click(within(drawer).getByRole('button', { name: '查询变更回执' }));

    await waitFor(() => {
      expect(within(drawer).getByText('已生效')).toBeInTheDocument();
      expect(within(drawer).getByText('9'.repeat(64))).toBeInTheDocument();
    });

    // Switch to activation lookup
    await user.click(within(drawer).getByRole('button', { name: '查询激活状态' }));

    await waitFor(() => {
      expect(within(drawer).getByText('enabled')).toBeInTheDocument();
      expect(within(drawer).getByText('8'.repeat(64))).toBeInTheDocument();
    });
  });
});
