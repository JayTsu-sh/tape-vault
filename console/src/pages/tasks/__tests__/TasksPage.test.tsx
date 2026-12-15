import React from 'react';
import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { LibraryProvider, useLibraryContext } from '@/context/LibraryContext';
import { TaskTrackerProvider } from '@/context/TaskTrackerContext';
import { SharedIeDrawer } from '@/components/SharedIeDrawer';
import { PENDING_INTENTS_STORAGE_KEY } from '@/services/pendingIntents';
import type { PendingIntent } from '@/services/pendingIntents';
import { buildManagementRequest } from '@/services/tasksApi';
import type { ManagementTask } from '@/services/tasksApi';
import TasksPage from '../index';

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

const NS_A = '11111111-1111-4111-8111-111111111111';
const NS_B = '22222222-2222-4222-8222-222222222222';
const OP_QUEUED = 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1';
const OP_WAITING_IE = 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa2';
const OP_FAILED = 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa3';
const OP_PAGE2 = 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa4';
const OP_LIB_B = 'bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb1';
const OP_PENDING = 'cccccccc-cccc-4ccc-8ccc-ccccccccccc1';

function makeTask(
  overrides: Partial<ManagementTask> & {
    operation: string;
    status: ManagementTask['status'];
    library_serial?: string;
    namespace?: string;
    kind?: string;
    change?: Record<string, unknown>;
  },
): ManagementTask {
  const serial = overrides.library_serial ?? 'LIB-A';
  const namespace = overrides.namespace ?? NS_A;
  const epoch = overrides.epoch ?? 3;
  const kind = overrides.kind ?? 'library-rescan';
  const change = overrides.change ?? { kind };
  return {
    version: 1,
    library_serial: serial,
    namespace,
    operation: overrides.operation,
    epoch,
    request: buildManagementRequest({
      library: serial,
      namespace,
      epoch,
      operation: overrides.operation,
      change,
    }),
    fingerprint: 'a'.repeat(64),
    status: overrides.status,
    created_at_millis: overrides.created_at_millis ?? 1700000000000,
    completed_at_millis: overrides.completed_at_millis ?? null,
    owner_epoch: overrides.owner_epoch ?? (overrides.status === 'queued' ? 0 : 1),
    result: overrides.result ?? null,
    progress: overrides.progress ?? null,
    stage: overrides.stage ?? null,
    blocking_reason: overrides.blocking_reason ?? null,
    waiting_shared_ie: overrides.waiting_shared_ie,
  };
}

const LibrarySwitcherHelper: React.FC = () => {
  const { selectLibrary } = useLibraryContext();
  return (
    <div>
      <button type="button" onClick={() => selectLibrary('LIB-A')}>
        switch-to-LIB-A
      </button>
      <button type="button" onClick={() => selectLibrary('LIB-B')}>
        switch-to-LIB-B
      </button>
    </div>
  );
};

describe('TasksPage (P07 任务中心)', () => {
  const originalFetch = global.fetch;

  afterEach(() => {
    global.fetch = originalFetch;
    jest.restoreAllMocks();
  });

  it('supports ALL_LIBRARIES scope, status filter pills, cursor pagination, library switch cursor reset, and hides internal jargon (AC01, AC02, AC12)', async () => {
    const requestedTaskUrls: string[] = [];

    const queuedTask = makeTask({
      operation: OP_QUEUED,
      status: 'queued',
      kind: 'media-validate',
      change: { kind: 'media-validate', barcode: 'AA001L8' },
      created_at_millis: 1700000003000,
    });
    const failedTask = makeTask({
      operation: OP_FAILED,
      status: 'failed',
      kind: 'media-reclaim',
      change: { kind: 'media-reclaim', barcode: 'AA003L8' },
      created_at_millis: 1700000002000,
      completed_at_millis: 1700000009000,
      result: { error: 'drive_busy', detail: '目标驱动器当前忙碌，无法装载磁带' },
    });
    const page2Task = makeTask({
      operation: OP_PAGE2,
      status: 'succeeded',
      kind: 'pool',
      change: { kind: 'pool', name: 'PA' },
      created_at_millis: 1700000001000,
    });
    const libBTask = makeTask({
      operation: OP_LIB_B,
      status: 'succeeded',
      library_serial: 'LIB-B',
      namespace: NS_B,
      epoch: 1,
      kind: 'library-rescan',
      change: { kind: 'library-rescan' },
      created_at_millis: 1700000004000,
    });

    global.fetch = jest.fn(async (url: string) => {
      if (url === '/api/admin/libraries') {
        return jsonResponse(200, {
          version: 1,
          items: [
            { library_serial: 'LIB-A', name: '库 A', namespace: NS_A },
            { library_serial: 'LIB-B', name: '库 B', namespace: NS_B },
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
          window: { first_retained: 1, accepting: 1 },
        });
      }
      if (url.startsWith('/api/libraries/LIB-A/admin/tasks?')) {
        requestedTaskUrls.push(url);
        if (url.includes('after=cursor-a2')) {
          return jsonResponse(200, {
            library_serial: 'LIB-A',
            namespace: NS_A,
            items: [page2Task],
            next: null,
          });
        }
        return jsonResponse(200, {
          library_serial: 'LIB-A',
          namespace: NS_A,
          items: [queuedTask, failedTask],
          next: 'cursor-a2',
        });
      }
      if (url.startsWith('/api/libraries/LIB-B/admin/tasks?')) {
        requestedTaskUrls.push(url);
        return jsonResponse(200, {
          library_serial: 'LIB-B',
          namespace: NS_B,
          items: [libBTask],
          next: null,
        });
      }
      return jsonResponse(404, { error: 'not_found' });
    }) as unknown as typeof fetch;

    const user = userEvent.setup();
    render(
      <LibraryProvider>
        <TaskTrackerProvider storage={createMemoryStorage()}>
          <LibrarySwitcherHelper />
          <TasksPage />
        </TaskTrackerProvider>
      </LibraryProvider>,
    );

    // Default scope is ALL_LIBRARIES -> shows tasks from both LIB-A and LIB-B
    await waitFor(() => {
      expect(screen.getByText('AA001L8')).toBeInTheDocument();
      expect(screen.getByText('AA003L8')).toBeInTheDocument();
      expect(screen.getByText('LIB-B')).toBeInTheDocument();
    });

    // Status filter pills: filter to 排队中
    await user.click(screen.getByRole('radio', { name: '排队中' }));
    expect(screen.getByText('AA001L8')).toBeInTheDocument();
    expect(screen.queryByText('AA003L8')).not.toBeInTheDocument();

    // Filter back to 全部
    await user.click(screen.getByRole('radio', { name: '全部' }));
    await waitFor(() => {
      expect(screen.getByText('AA003L8')).toBeInTheDocument();
    });

    // Open detail drawer on failed task and verify no internal jargon
    const failedRow = screen.getByText('AA003L8').closest('tr')!;
    await user.click(within(failedRow).getByRole('button', { name: /详\s*情/ }));
    await waitFor(() => {
      expect(screen.getByText('任务详情')).toBeInTheDocument();
      expect(
        screen.getAllByText(/目标驱动器当前忙碌，无法装载磁带/).length,
      ).toBeGreaterThanOrEqual(1);
    });
    expect(screen.queryByText(/owner_epoch/i)).not.toBeInTheDocument();
    expect(screen.queryByText(/请求指纹/)).not.toBeInTheDocument();

    // Switch to LIB-A -> navigate to page 2 -> switch to LIB-B -> cursor MUST reset
    await user.click(screen.getByText('switch-to-LIB-A'));
    await waitFor(() => {
      expect(screen.getByText('AA001L8')).toBeInTheDocument();
    });

    await user.click(screen.getByRole('button', { name: /下一页/ }));
    await waitFor(() => {
      expect(screen.getByText('PA')).toBeInTheDocument();
    });
    expect(requestedTaskUrls).toContain(
      '/api/libraries/LIB-A/admin/tasks?limit=100&after=cursor-a2',
    );

    await user.click(screen.getByText('switch-to-LIB-B'));
    await waitFor(() => {
      expect(screen.getByText('LIB-B')).toBeInTheDocument();
    });
    expect(requestedTaskUrls[requestedTaskUrls.length - 1]).toBe(
      '/api/libraries/LIB-B/admin/tasks?limit=100',
    );
  });

  it('AC11: shows Cancel only for queued tasks, handles 409 cancel race by re-querying original task without false cancel, and shows stage text when no reliable percentage exists', async () => {
    let getTaskCalls = 0;
    const queuedTask = makeTask({
      operation: OP_QUEUED,
      status: 'queued',
      kind: 'media-validate',
      change: { kind: 'media-validate', barcode: 'AA001L8' },
      stage: '排队等待执行',
      progress: null,
    });
    const runningVersion: ManagementTask = {
      ...queuedTask,
      status: 'running',
      stage: '正在校验磁带标签与索引',
      progress: null,
    };

    global.fetch = jest.fn(async (url: string, init?: RequestInit) => {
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
          window: { first_retained: 1, accepting: 3 },
        });
      }
      if (url.startsWith('/api/libraries/LIB-A/admin/tasks?')) {
        return jsonResponse(200, {
          library_serial: 'LIB-A',
          namespace: NS_A,
          items: [queuedTask],
          next: null,
        });
      }
      if (url === `/api/libraries/LIB-A/admin/tasks/3/${OP_QUEUED}/cancel` && init?.method === 'POST') {
        return jsonResponse(409, {
          error: 'task_not_cancellable',
          detail: '当前状态 running 不可取消',
        });
      }
      if (url === `/api/libraries/LIB-A/admin/tasks/3/${OP_QUEUED}`) {
        getTaskCalls += 1;
        return jsonResponse(200, runningVersion);
      }
      return jsonResponse(404, { error: 'not_found' });
    }) as unknown as typeof fetch;

    const user = userEvent.setup();
    render(
      <LibraryProvider>
        <TaskTrackerProvider storage={createMemoryStorage()}>
          <TasksPage />
        </TaskTrackerProvider>
      </LibraryProvider>,
    );

    await waitFor(() => {
      expect(screen.getByText('AA001L8')).toBeInTheDocument();
    });

    const row = screen.getByText('AA001L8').closest('tr')!;
    // Stage text shown instead of fabricated percentage
    expect(within(row).getByText('排队等待执行')).toBeInTheDocument();
    expect(within(row).queryByText(/%/)).not.toBeInTheDocument();

    // Cancel button is present for queued task
    const cancelBtn = within(row).getByRole('button', { name: /取\s*消/ });
    await user.click(cancelBtn);

    // On 409 race, re-queries original task -> updates row to 执行中 & removes Cancel button
    await waitFor(() => {
      expect(getTaskCalls).toBe(1);
      expect(within(row).getByText('执行中')).toBeInTheDocument();
      expect(within(row).getByText('正在校验磁带标签与索引')).toBeInTheDocument();
    });
    expect(within(row).queryByRole('button', { name: /取\s*消/ })).not.toBeInTheDocument();
    expect(within(row).queryByText('已取消')).not.toBeInTheDocument();
    expect(within(row).queryByText(/%/)).not.toBeInTheDocument();
  });

  it('AC14: opens SharedIeDrawer for a waiting task and preserves focus and detail state on return', async () => {
    const waitingTask = makeTask({
      operation: OP_WAITING_IE,
      status: 'running',
      kind: 'media-move',
      change: { kind: 'media-move', barcode: 'AA005L8', destination: 'ieslot' },
      stage: '等待可用位置',
      blocking_reason: '库 A 的共享进出口暂无空位',
      waiting_shared_ie: true,
    });

    global.fetch = jest.fn(async (url: string) => {
      if (url === '/api/admin/libraries') {
        return jsonResponse(200, {
          version: 1,
          items: [
            {
              library_serial: 'LIB-A',
              name: '库 A',
              namespace: NS_A,
              shared_ie_slots: [
                {
                  address: 1,
                  display_index: 1,
                  status: 'data',
                  barcode: 'AA001L8',
                  pool_name: 'PA',
                  logical_library_name: 'A1',
                },
                {
                  address: 2,
                  display_index: 2,
                  status: 'data',
                  barcode: 'AA002L8',
                  pool_name: 'PA',
                  logical_library_name: 'A1',
                },
              ],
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
      if (url.startsWith('/api/libraries/LIB-A/admin/tasks?')) {
        return jsonResponse(200, {
          library_serial: 'LIB-A',
          namespace: NS_A,
          items: [waitingTask],
          next: null,
        });
      }
      return jsonResponse(404, { error: 'not_found' });
    }) as unknown as typeof fetch;

    const user = userEvent.setup();
    render(
      <LibraryProvider>
        <TaskTrackerProvider storage={createMemoryStorage()}>
          <TasksPage />
          <SharedIeDrawer />
        </TaskTrackerProvider>
      </LibraryProvider>,
    );

    await waitFor(() => {
      expect(screen.getByText('AA005L8')).toBeInTheDocument();
      expect(screen.getByText('库 A 的共享进出口暂无空位')).toBeInTheDocument();
    });

    // Open Detail Drawer first, then click 查看共享进出口 inside the detail drawer
    const waitingRow = screen.getByText('AA005L8').closest('tr')!;
    await user.click(within(waitingRow).getByRole('button', { name: /详\s*情/ }));
    await waitFor(() => {
      expect(screen.getByText('任务详情')).toBeInTheDocument();
    });

    // Click 查看共享进出口
    const viewIeButtons = screen.getAllByRole('button', { name: /查看共享进出口/ });
    await user.click(viewIeButtons[viewIeButtons.length - 1]);

    // SharedIeDrawer opens showing 库 A's two occupied shared I/E slots
    await waitFor(() => {
      expect(screen.getByText(/共享 I\/E 槽位 · 库 A/)).toBeInTheDocument();
      expect(screen.getByText('已占用 2 / 共 2')).toBeInTheDocument();
      expect(screen.getByText('AA001L8')).toBeInTheDocument();
      expect(screen.getByText('AA002L8')).toBeInTheDocument();
    });

    // Close SharedIeDrawer via 返回原任务 -> focus and detail state remain on original task!
    await user.click(screen.getByRole('button', { name: /返回原任务/ }));
    await waitFor(() => {
      expect(screen.getByText('任务详情')).toBeInTheDocument();
      expect(screen.getByText(OP_WAITING_IE)).toBeInTheDocument();
    });
    expect(waitingRow).toHaveAttribute('data-focused-task', 'true');
  });

  it('renders pending intents as 结果待确认 and retries with exact same operation UUID and canonical JSON body', async () => {
    const canonicalBody = `{"change":{"kind":"library-rescan"},"epoch":3,"library":"LIB-A","namespace":"${NS_A}","operation":"${OP_PENDING}","version":1}`;
    const persisted: PendingIntent[] = [
      {
        operation: OP_PENDING,
        librarySerial: 'LIB-A',
        namespace: NS_A,
        epoch: 3,
        kind: 'library-rescan',
        summary: '物理带库 LIB-A 重新盘点',
        method: 'POST',
        path: '/libraries/LIB-A/admin/library/rescan',
        body: canonicalBody,
        createdAt: '2026-12-15T04:00:00.000Z',
        status: 'result_unknown',
        lastError: 'network_error：Failed to fetch',
      },
    ];
    const storage = createMemoryStorage({
      [PENDING_INTENTS_STORAGE_KEY]: JSON.stringify(persisted),
    });

    const retriedBodies: string[] = [];

    global.fetch = jest.fn(async (url: string, init?: RequestInit) => {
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
          window: { first_retained: 1, accepting: 3 },
        });
      }
      if (url.startsWith('/api/libraries/LIB-A/admin/tasks?')) {
        return jsonResponse(200, {
          library_serial: 'LIB-A',
          namespace: NS_A,
          items: [],
          next: null,
        });
      }
      if (url === `/api/libraries/LIB-A/admin/tasks/3/${OP_PENDING}`) {
        return jsonResponse(404, { error: 'task_not_found' });
      }
      if (url === '/api/libraries/LIB-A/admin/library/rescan' && init?.method === 'POST') {
        retriedBodies.push(String(init.body ?? ''));
        return jsonResponse(202, makeTask({ operation: OP_PENDING, status: 'queued' }));
      }
      return jsonResponse(404, { error: 'not_found' });
    }) as unknown as typeof fetch;

    const user = userEvent.setup();
    render(
      <LibraryProvider>
        <TaskTrackerProvider storage={storage}>
          <TasksPage />
        </TaskTrackerProvider>
      </LibraryProvider>,
    );

    await waitFor(() => {
      expect(screen.getByText('暂时无法确认结果，请查看原任务')).toBeInTheDocument();
      expect(screen.getByText(OP_PENDING)).toBeInTheDocument();
    });

    // Dismiss disabled until 404 confirmed
    expect(screen.getByRole('button', { name: /移\s*除/ })).toBeDisabled();

    // Click 查看原任务 -> 404 -> remove becomes enabled
    await user.click(screen.getByRole('button', { name: /查看原任务/ }));
    await waitFor(() => {
      expect(screen.getByRole('button', { name: /移\s*除/ })).toBeEnabled();
    });

    // Retry with exact same operation UUID & canonical JSON body
    await user.click(screen.getByRole('button', { name: /按原操作重试/ }));
    await waitFor(() => {
      expect(retriedBodies).toEqual([canonicalBody]);
      expect(screen.queryByText('暂时无法确认结果，请查看原任务')).not.toBeInTheDocument();
    });
  });
});
