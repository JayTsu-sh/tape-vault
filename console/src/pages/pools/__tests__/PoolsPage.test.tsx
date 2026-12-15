import React from 'react';
import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { LibraryProvider } from '@/context/LibraryContext';
import { TaskTrackerProvider } from '@/context/TaskTrackerContext';
import { PENDING_INTENTS_STORAGE_KEY } from '@/services/pendingIntents';
import type { PendingIntent } from '@/services/pendingIntents';
import type { PoolRecord } from '@/services/poolsApi';
import PoolsPage from '../index';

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
const LL1 = '22222222-2222-4222-8222-222222222222';
const POOL_A_ID = '33333333-3333-4333-8333-333333333331';
const POOL_B_ID = '33333333-3333-4333-8333-333333333332';
const POOL_LL_ID = '33333333-3333-4333-8333-333333333333';

const POOL_A: PoolRecord = {
  id: POOL_A_ID,
  library_serial: 'LIB01',
  name: 'archive-pool',
  file_limit: 1000000,
  revision: 3,
  created_at_millis: 1700000000000,
  created_at: '2023-11-14T22:13:20.000Z',
  policy: {
    media_restriction: 'LTO8',
    mount_limit: 2,
    low_space_warning_enabled: true,
    low_space_warning_threshold: 10,
    no_space_warning_enabled: true,
  },
};

const POOL_B: PoolRecord = {
  id: POOL_B_ID,
  library_serial: 'LIB01',
  name: 'cold-pool',
  file_limit: 500000,
  revision: 1,
  created_at_millis: 1700000005000,
  created_at: '2023-11-14T22:13:25.000Z',
  policy: {
    media_restriction: 'none',
    mount_limit: 0,
    low_space_warning_enabled: true,
    low_space_warning_threshold: 0,
    no_space_warning_enabled: true,
  },
};

const POOL_LL: PoolRecord = {
  id: POOL_LL_ID,
  library_serial: 'LIB01',
  name: 'll-prod-pool',
  file_limit: 250000,
  revision: 1,
  created_at_millis: 1700000010000,
  created_at: '2023-11-14T22:13:30.000Z',
  policy: {
    media_restriction: 'LTO9',
    mount_limit: 1,
    low_space_warning_enabled: false,
    low_space_warning_threshold: 5,
    no_space_warning_enabled: true,
  },
};

function handleCommonBootstrap(url: string) {
  if (url === '/api/cluster') {
    return jsonResponse(200, {
      id: 1,
      role: 'Leader',
      leader: 1,
      term: 1,
      applied_index: 1,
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
      namespace: NS1,
      window: { first_retained: 1, accepting: 4 },
    });
  }
  if (url === '/api/libraries/LIB01/admin/logical-libraries') {
    return jsonResponse(200, {
      version: 1,
      library_serial: 'LIB01',
      namespace: NS1,
      items: [{ id: LL1, name: 'll-prod', revision: 1 }],
    });
  }
  return null;
}

describe('PoolsPage', () => {
  const originalFetch = global.fetch;

  afterEach(() => {
    global.fetch = originalFetch;
    jest.useRealTimers();
    jest.restoreAllMocks();
  });

  it('supports logical-library filter with header & cursor reset, name search, pagination, and detail drawer with tape summary', async () => {
    const poolListCalls: Array<{ url: string; ll?: string }> = [];

    global.fetch = jest.fn(async (url: string, init?: RequestInit) => {
      const common = handleCommonBootstrap(url);
      if (common) {
        return common;
      }
      const headers = (init?.headers ?? {}) as Record<string, string>;
      if (url.startsWith('/api/libraries/LIB01/admin/pools?')) {
        const ll = headers['x-tapers-logical-library'];
        poolListCalls.push({ url, ll });
        if (ll === LL1) {
          return jsonResponse(200, {
            library_serial: 'LIB01',
            namespace: NS1,
            logical_library: LL1,
            items: [POOL_LL],
            next: null,
          });
        }
        if (url.includes('after=cursor-p2')) {
          return jsonResponse(200, {
            library_serial: 'LIB01',
            namespace: NS1,
            items: [POOL_B],
            next: null,
          });
        }
        return jsonResponse(200, {
          library_serial: 'LIB01',
          namespace: NS1,
          items: [POOL_A],
          next: 'cursor-p2',
        });
      }
      if (url === `/api/libraries/LIB01/admin/pools/${POOL_A_ID}`) {
        return jsonResponse(200, {
          library_serial: 'LIB01',
          namespace: NS1,
          pool: POOL_A,
        });
      }
      if (url.startsWith(`/api/libraries/LIB01/admin/pools/${POOL_A_ID}/tapes`)) {
        return jsonResponse(200, {
          version: 1,
          library_serial: 'LIB01',
          namespace: NS1,
          pool: POOL_A_ID,
          items: [
            { barcode: 'T00001L8', state: 'appendable', status: 'ok', online: true },
            { barcode: 'T00002L8', state: 'appendable', status: 'warning', online: false },
          ],
          next: null,
        });
      }
      return jsonResponse(404, { error: 'not_found' });
    }) as unknown as typeof fetch;

    const user = userEvent.setup();
    render(
      <LibraryProvider>
        <TaskTrackerProvider storage={createMemoryStorage()}>
          <PoolsPage />
        </TaskTrackerProvider>
      </LibraryProvider>,
    );

    // Page 1 loads
    expect(await screen.findByText('archive-pool')).toBeInTheDocument();

    // Open Detail Drawer
    await user.click(screen.getByRole('button', { name: '详情' }));
    const drawer = await screen.findByRole('dialog');
    expect(within(drawer).getByText(POOL_A_ID)).toBeInTheDocument();
    expect(within(drawer).getByText('LTO8')).toBeInTheDocument();
    expect(await within(drawer).findByText('T00001L8')).toBeInTheDocument();
    expect(within(drawer).getByText('T00002L8')).toBeInTheDocument();

    // Close drawer
    await user.click(within(drawer).getByRole('button', { name: 'Close' }));

    // Next page uses cursor
    await user.click(screen.getByRole('button', { name: /下一页/ }));
    expect(await screen.findByText('cold-pool')).toBeInTheDocument();
    expect(poolListCalls.some((c) => c.url.includes('after=cursor-p2'))).toBe(true);

    // Switch Logical Library filter -> sends x-tapers-logical-library AND resets cursor (no after=)
    const llSelect = screen.getByRole('combobox', { name: '逻辑带库筛选' });
    await user.click(llSelect);
    const llOption = await screen.findByText('ll-prod');
    await user.click(llOption);

    expect(await screen.findByText('ll-prod-pool')).toBeInTheDocument();
    const lastCall = poolListCalls[poolListCalls.length - 1];
    expect(lastCall.ll).toBe(LL1);
    expect(lastCall.url).not.toContain('after=');

    // Name search filters displayed rows
    const searchInput = screen.getByPlaceholderText('按存储池名称或 UUID 搜索');
    await user.type(searchInput, 'non-existent');
    await waitFor(() => {
      expect(screen.queryByText('ll-prod-pool')).not.toBeInTheDocument();
    });
  }, 15000);

  it('supports create pool preview, requires DestructiveConfirmModal for confirm_format, polls creation status, and persists PendingIntent on disconnect', async () => {
    const storage = createMemoryStorage();
    let createCalls = 0;
    let statusCalls = 0;
    const capturedCreateBodies: Array<Record<string, unknown>> = [];
    let failCreateWithNetwork = false;

    global.fetch = jest.fn(async (url: string, init?: RequestInit) => {
      const common = handleCommonBootstrap(url);
      if (common) {
        return common;
      }
      if (url.startsWith('/api/libraries/LIB01/admin/pools?')) {
        return jsonResponse(200, {
          library_serial: 'LIB01',
          namespace: NS1,
          items: [POOL_A],
          next: null,
        });
      }
      if (url === '/api/libraries/LIB01/admin/pool-create/preview' && init?.method === 'POST') {
        return jsonResponse(200, {
          version: 1,
          library_serial: 'LIB01',
          namespace: NS1,
          status: 'eligible',
          name: 'new-tape-pool',
          name_available: true,
          file_limit: 1000000,
          tapes: [{ barcode: 'T00001L8', status: 'eligible', format_required: true }],
        });
      }
      if (url === '/api/libraries/LIB01/admin/pools' && init?.method === 'POST') {
        createCalls += 1;
        const parsedBody = JSON.parse(String(init.body)) as Record<string, unknown>;
        capturedCreateBodies.push(parsedBody);
        if (failCreateWithNetwork) {
          throw new Error('socket hang up');
        }
        return jsonResponse(202, {
          version: 1,
          library_serial: 'LIB01',
          namespace: NS1,
          id: parsedBody.id,
          name: parsedBody.name,
          file_limit: parsedBody.file_limit,
          status: 'running',
          confirm_format: true,
          tapes: [{ barcode: 'T00001L8', status: 'running' }],
          detail: null,
          pool: null,
        });
      }
      if (url.startsWith('/api/libraries/LIB01/admin/pool-create/')) {
        statusCalls += 1;
        const id = url.split('/').pop()!;
        return jsonResponse(200, {
          version: 1,
          library_serial: 'LIB01',
          namespace: NS1,
          id,
          name: 'new-tape-pool',
          file_limit: 1000000,
          status: 'succeeded',
          confirm_format: true,
          tapes: [{ barcode: 'T00001L8', status: 'succeeded' }],
          detail: null,
          pool: { ...POOL_B, id, name: 'new-tape-pool' },
        });
      }
      return jsonResponse(404, { error: 'not_found' });
    }) as unknown as typeof fetch;

    const user = userEvent.setup();
    render(
      <LibraryProvider>
        <TaskTrackerProvider storage={storage}>
          <PoolsPage />
        </TaskTrackerProvider>
      </LibraryProvider>,
    );

    expect(await screen.findByText('archive-pool')).toBeInTheDocument();

    // Open Create Pool drawer
    await user.click(screen.getByRole('button', { name: /新建存储池/ }));
    const drawer = await screen.findByRole('dialog');

    await user.type(within(drawer).getByPlaceholderText('例如：archive-pool'), 'new-tape-pool');
    await user.type(
      within(drawer).getByPlaceholderText(/输入磁带条码/),
      'T00001L8',
    );

    // Click read-only Preview
    await user.click(within(drawer).getByRole('button', { name: /预检/ }));
    expect(await within(drawer).findByText('可创建 (eligible)')).toBeInTheDocument();
    expect(within(drawer).getAllByText('T00001L8').length).toBeGreaterThanOrEqual(2);

    // Enable confirm_format and click submit -> must open DestructiveConfirmModal
    await user.click(within(drawer).getByLabelText(/确认格式化/));
    await user.click(within(drawer).getByRole('button', { name: '提交创建' }));

    expect(createCalls).toBe(0);
    const confirmModal = await screen.findByText('高危操作警告');
    const modalRoot = confirmModal.closest('.ant-modal') as HTMLElement;
    expect(within(modalRoot).getByText('T00001L8')).toBeInTheDocument();

    // Confirm modal
    await user.click(
      within(modalRoot).getByLabelText('我已充分了解上述不可逆影响，并确认执行此操作'),
    );
    await user.click(within(modalRoot).getByRole('button', { name: /确\s*认\s*执\s*行/ }));

    await waitFor(() => {
      expect(createCalls).toBe(1);
    });
    expect(capturedCreateBodies[0]?.confirm_format).toBe(true);
    expect(capturedCreateBodies[0]?.tapes).toEqual(['T00001L8']);

    // Manual refresh button on active creation tracker polls status to succeeded
    const refreshStatusBtn = await screen.findByRole('button', { name: '刷新建池状态' });
    await user.click(refreshStatusBtn);
    await waitFor(() => {
      expect(statusCalls).toBeGreaterThanOrEqual(1);
    });
    expect(await screen.findByText('建池已完成')).toBeInTheDocument();

    // Now test network disconnect -> PendingIntent persisted with original pool creation UUID
    failCreateWithNetwork = true;
    await user.click(screen.getByRole('button', { name: /新建存储池/ }));
    const drawer2 = await screen.findByRole('dialog');
    await user.type(within(drawer2).getByPlaceholderText('例如：archive-pool'), 'timeout-pool');
    await user.type(within(drawer2).getByPlaceholderText(/输入磁带条码/), 'T00009L8');
    await user.click(within(drawer2).getByRole('button', { name: '提交创建' }));

    await waitFor(() => {
      expect(createCalls).toBe(2);
    });
    const rawSaved = storage.getItem(PENDING_INTENTS_STORAGE_KEY);
    expect(rawSaved).not.toBeNull();
    const intents = JSON.parse(rawSaved!) as PendingIntent[];
    expect(intents).toHaveLength(1);
    expect(intents[0].status).toBe('result_unknown');
    expect(intents[0].operation).toBe(capturedCreateBodies[1]?.id);
    expect(intents[0].statusPath).toBe(
      `/libraries/LIB01/admin/pool-create/${String(capturedCreateBodies[1]?.id)}`,
    );
  }, 20000);

  it('edits pool policy via PATCH and enforces destructive gate & verbatim refusal error on delete', async () => {
    const patchCalls: Array<{ url: string; body: string }> = [];
    const deleteCalls: Array<{ url: string; body: string }> = [];

    global.fetch = jest.fn(async (url: string, init?: RequestInit) => {
      const common = handleCommonBootstrap(url);
      if (common) {
        return common;
      }
      if (url.startsWith('/api/libraries/LIB01/admin/pools?')) {
        return jsonResponse(200, {
          library_serial: 'LIB01',
          namespace: NS1,
          items: [POOL_A],
          next: null,
        });
      }
      if (url === `/api/libraries/LIB01/admin/pools/${POOL_A_ID}` && init?.method === 'PATCH') {
        const body = String(init.body);
        patchCalls.push({ url, body });
        const parsed = JSON.parse(body);
        return jsonResponse(202, {
          version: 1,
          library_serial: 'LIB01',
          namespace: NS1,
          operation: parsed.operation,
          epoch: parsed.epoch,
          request: parsed,
          fingerprint: 'a'.repeat(64),
          status: 'queued',
          created_at_millis: 1700000000000,
          completed_at_millis: null,
          owner_epoch: 0,
          result: null,
        });
      }
      if (url === `/api/libraries/LIB01/admin/pools/${POOL_A_ID}` && init?.method === 'DELETE') {
        const body = String(init.body);
        deleteCalls.push({ url, body });
        return jsonResponse(409, {
          error: 'pool_conflict',
          detail: '存储池仍包含 2 盘磁带，无法删除',
        });
      }
      return jsonResponse(404, { error: 'not_found' });
    }) as unknown as typeof fetch;

    const user = userEvent.setup();
    render(
      <LibraryProvider>
        <TaskTrackerProvider storage={createMemoryStorage()}>
          <PoolsPage />
        </TaskTrackerProvider>
      </LibraryProvider>,
    );

    expect(await screen.findByText('archive-pool')).toBeInTheDocument();

    // Edit Pool Policy
    await user.click(screen.getByRole('button', { name: '编辑策略' }));
    const editDrawer = await screen.findByRole('dialog');
    const mediaInput = within(editDrawer).getByLabelText('介质约束 (media_restriction)');
    await user.clear(mediaInput);
    await user.type(mediaInput, 'LTO9');
    await user.click(within(editDrawer).getByRole('button', { name: '保存策略' }));

    await waitFor(() => {
      expect(patchCalls).toHaveLength(1);
    });
    const sentPatch = JSON.parse(patchCalls[0].body);
    expect(sentPatch.change.kind).toBe('pool');
    expect(sentPatch.change.id).toBe(POOL_A_ID);
    expect(sentPatch.change.revision).toBe(3);
    expect(sentPatch.change.patch).toEqual({ media_restriction: 'LTO9' });
    expect('logical_library' in sentPatch.change).toBe(false);

    // Delete Pool -> must open DestructiveConfirmModal first
    await user.click(screen.getByRole('button', { name: '删除' }));
    expect(deleteCalls).toHaveLength(0);

    const warnTitle = await screen.findByText('高危操作警告');
    const modalRoot = warnTitle.closest('.ant-modal') as HTMLElement;
    await user.type(
      within(modalRoot).getByPlaceholderText('请输入 archive-pool 以确认'),
      'archive-pool',
    );
    await user.click(
      within(modalRoot).getByLabelText('我已充分了解上述不可逆影响，并确认执行此操作'),
    );
    await user.click(within(modalRoot).getByRole('button', { name: /确\s*认\s*执\s*行/ }));

    await waitFor(() => {
      expect(deleteCalls).toHaveLength(1);
    });
    const sentDelete = JSON.parse(deleteCalls[0].body);
    expect(sentDelete.change.kind).toBe('pool-delete');
    expect(sentDelete.change.id).toBe(POOL_A_ID);
    expect(sentDelete.change.revision).toBe(3);

    // Verbatim backend refusal reason is displayed
    expect(await screen.findByText(/存储池仍包含 2 盘磁带，无法删除/)).toBeInTheDocument();
  }, 20000);

  it('supports looking up tape-backed pool creation progress by UUID and surfaces detail drawer fetch errors', async () => {
    const CREATE_UUID = 'eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee';
    global.fetch = jest.fn(async (url: string) => {
      const common = handleCommonBootstrap(url);
      if (common) {
        return common;
      }
      if (url.startsWith('/api/libraries/LIB01/admin/pools?')) {
        return jsonResponse(200, {
          library_serial: 'LIB01',
          namespace: NS1,
          items: [POOL_A],
          next: null,
        });
      }
      if (url === `/api/libraries/LIB01/admin/pool-create/${CREATE_UUID}`) {
        return jsonResponse(200, {
          id: CREATE_UUID,
          name: 'restored-pool',
          status: 'succeeded',
          confirm_format: true,
          detail: '已完成 2 盘磁带初始化',
        });
      }
      if (url === `/api/libraries/LIB01/admin/pools/${POOL_A_ID}`) {
        return jsonResponse(503, { error: 'detail_unavailable', detail: '存储池详情暂不可用' });
      }
      if (url.startsWith(`/api/libraries/LIB01/admin/pools/${POOL_A_ID}/tapes`)) {
        return jsonResponse(503, { error: 'tapes_unavailable', detail: '池内磁带列表暂不可用' });
      }
      return jsonResponse(404, { error: 'not_found' });
    }) as unknown as typeof fetch;

    const user = userEvent.setup();
    render(
      <LibraryProvider>
        <TaskTrackerProvider storage={createMemoryStorage()}>
          <PoolsPage />
        </TaskTrackerProvider>
      </LibraryProvider>,
    );

    expect(await screen.findByText('archive-pool')).toBeInTheDocument();

    // Lookup pool creation progress by UUID
    await user.click(screen.getByRole('button', { name: /按建池 UUID 查询进度/ }));
    const lookupDrawer = await screen.findByRole('dialog');
    await user.type(within(lookupDrawer).getByLabelText('建池 UUID'), CREATE_UUID);
    await user.click(within(lookupDrawer).getByRole('button', { name: '查询进度' }));

    await waitFor(() => {
      expect(within(lookupDrawer).getByText('restored-pool')).toBeInTheDocument();
      expect(within(lookupDrawer).getByText('已完成 2 盘磁带初始化')).toBeInTheDocument();
    });
    await user.click(within(lookupDrawer).getByRole('button', { name: /close/i }));

    // Open detail drawer when getPool + listPoolTapesSummary fail -> errors MUST be surfaced
    await user.click(screen.getByRole('button', { name: '详情' }));
    const detailDrawer = await screen.findByRole('dialog');
    await waitFor(() => {
      expect(within(detailDrawer).getByText(/存储池详情暂不可用/)).toBeInTheDocument();
      expect(within(detailDrawer).getByText(/池内磁带列表暂不可用/)).toBeInTheDocument();
    });
  });
});
