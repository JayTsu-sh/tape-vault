import React from 'react';
import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { LibraryProvider, useLibraryContext } from '@/context/LibraryContext';
import { TaskTrackerProvider } from '@/context/TaskTrackerContext';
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

const NS1 = '11111111-1111-4111-8111-111111111111';
const NS2 = '22222222-2222-4222-8222-222222222222';
const OP_QUEUED = 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1';
const OP_RUNNING = 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa2';
const OP_FAILED = 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa3';
const OP_PAGE2 = 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa4';
const OP_LIB2 = 'bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb1';
const OP_PENDING = 'cccccccc-cccc-4ccc-8ccc-ccccccccccc1';

function makeTask(
  overrides: Partial<ManagementTask> & {
    operation: string;
    status: ManagementTask['status'];
    library_serial?: string;
    namespace?: string;
    kind?: string;
  },
): ManagementTask {
  const serial = overrides.library_serial ?? 'LIB01';
  const namespace = overrides.namespace ?? NS1;
  const epoch = overrides.epoch ?? 2;
  const kind = overrides.kind ?? 'library-rescan';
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
      change: { kind },
    }),
    fingerprint: 'a'.repeat(64),
    status: overrides.status,
    created_at_millis: overrides.created_at_millis ?? 1700000000000,
    completed_at_millis: overrides.completed_at_millis ?? null,
    owner_epoch: overrides.owner_epoch ?? (overrides.status === 'queued' ? 0 : 1),
    result: overrides.result ?? null,
  };
}

const LibrarySwitcherHelper: React.FC = () => {
  const { selectLibrary } = useLibraryContext();
  return (
    <button type="button" onClick={() => selectLibrary('LIB02')}>
      switch-to-LIB02
    </button>
  );
};

describe('TasksPage', () => {
  const originalFetch = global.fetch;

  afterEach(() => {
    global.fetch = originalFetch;
    jest.restoreAllMocks();
  });

  it('supports cursor pagination (100/page), resets cursor on library switch, shows detail drawer, and enforces queued-only cancel', async () => {
    const requestedTaskUrls: string[] = [];
    const cancelledUrls: string[] = [];

    const queuedTask = makeTask({ operation: OP_QUEUED, status: 'queued', kind: 'library-rescan' });
    const runningTask = makeTask({ operation: OP_RUNNING, status: 'running', kind: 'media-move' });
    const failedTask = makeTask({
      operation: OP_FAILED,
      status: 'failed',
      kind: 'media-reclaim',
      completed_at_millis: 1700000009000,
      result: { error: 'drive_busy', detail: '目标驱动器当前忙碌，无法装载磁带' },
    });
    const page2Task = makeTask({ operation: OP_PAGE2, status: 'succeeded', kind: 'pool' });
    const lib2Task = makeTask({
      operation: OP_LIB2,
      status: 'succeeded',
      library_serial: 'LIB02',
      namespace: NS2,
      kind: 'drive',
    });

    global.fetch = jest.fn(async (url: string, init?: RequestInit) => {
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
          items: [
            { library_serial: 'LIB01', name: 'LIB01' },
            { library_serial: 'LIB02', name: 'LIB02' },
          ],
        });
      }
      if (url === '/api/libraries/LIB01/admin/context') {
        return jsonResponse(200, {
          version: 1,
          library_serial: 'LIB01',
          namespace: NS1,
          window: { first_retained: 1, accepting: 2 },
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
      if (url.startsWith('/api/libraries/LIB01/admin/tasks?')) {
        requestedTaskUrls.push(url);
        if (url.includes('after=cursor-2')) {
          return jsonResponse(200, {
            library_serial: 'LIB01',
            namespace: NS1,
            items: [page2Task],
            next: null,
          });
        }
        return jsonResponse(200, {
          library_serial: 'LIB01',
          namespace: NS1,
          items: [queuedTask, runningTask, failedTask],
          next: 'cursor-2',
        });
      }
      if (url.startsWith('/api/libraries/LIB02/admin/tasks?')) {
        requestedTaskUrls.push(url);
        return jsonResponse(200, {
          library_serial: 'LIB02',
          namespace: NS2,
          items: [lib2Task],
          next: null,
        });
      }
      if (url.endsWith(`/cancel`) && init?.method === 'POST') {
        cancelledUrls.push(url);
        return jsonResponse(200, {
          ...queuedTask,
          status: 'cancelled',
          completed_at_millis: 1700000010000,
          result: { cancelled: true },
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

    // Wait for page 1 of LIB01
    await waitFor(() => {
      expect(screen.getByText(OP_QUEUED)).toBeInTheDocument();
      expect(screen.getByText(OP_RUNNING)).toBeInTheDocument();
      expect(screen.getByText(OP_FAILED)).toBeInTheDocument();
    });
    expect(requestedTaskUrls[0]).toBe('/api/libraries/LIB01/admin/tasks?limit=100');

    // Verify queued-only cancel button states
    const queuedRow = screen.getByText(OP_QUEUED).closest('tr')!;
    const runningRow = screen.getByText(OP_RUNNING).closest('tr')!;
    const failedRow = screen.getByText(OP_FAILED).closest('tr')!;

    expect(within(queuedRow).getByRole('button', { name: /取\s*消/ })).toBeEnabled();
    expect(within(runningRow).getByRole('button', { name: /取\s*消/ })).toBeDisabled();
    expect(within(failedRow).getByRole('button', { name: /取\s*消/ })).toBeDisabled();

    // Cancel queued task
    await user.click(within(queuedRow).getByRole('button', { name: /取\s*消/ }));
    await waitFor(() => {
      expect(cancelledUrls).toEqual([`/api/libraries/LIB01/admin/tasks/2/${OP_QUEUED}/cancel`]);
    });

    // Open detail drawer on failed task and verify verbatim error & intent
    await user.click(within(failedRow).getByRole('button', { name: /详\s*情/ }));
    await waitFor(() => {
      expect(screen.getByText('管理任务详情')).toBeInTheDocument();
      expect(
        screen.getAllByText(/目标驱动器当前忙碌，无法装载磁带/).length,
      ).toBeGreaterThanOrEqual(1);
    });

    // Navigate to page 2 using opaque cursor
    await user.click(screen.getByRole('button', { name: /下一页/ }));
    await waitFor(() => {
      expect(screen.getByText(OP_PAGE2)).toBeInTheDocument();
    });
    expect(requestedTaskUrls).toContain(
      '/api/libraries/LIB01/admin/tasks?limit=100&after=cursor-2',
    );

    // Switch physical library to LIB02 -> cursor MUST reset (no `after=` param)
    await user.click(screen.getByText('switch-to-LIB02'));
    await waitFor(() => {
      expect(screen.getByText(OP_LIB2)).toBeInTheDocument();
    });
    expect(requestedTaskUrls[requestedTaskUrls.length - 1]).toBe(
      '/api/libraries/LIB02/admin/tasks?limit=100',
    );
  });

  it('renders persisted pending intents after reload and retries with exact same operation UUID and canonical JSON body', async () => {
    const canonicalBody = `{"change":{"kind":"library-rescan"},"epoch":2,"library":"LIB01","namespace":"${NS1}","operation":"${OP_PENDING}","version":1}`;
    const persisted: PendingIntent[] = [
      {
        operation: OP_PENDING,
        librarySerial: 'LIB01',
        namespace: NS1,
        epoch: 2,
        kind: 'library-rescan',
        summary: '物理带库 LIB01 重新扫描',
        method: 'POST',
        path: '/libraries/LIB01/admin/library/rescan',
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
          window: { first_retained: 1, accepting: 2 },
        });
      }
      if (url.startsWith('/api/libraries/LIB01/admin/tasks?')) {
        return jsonResponse(200, {
          library_serial: 'LIB01',
          namespace: NS1,
          items: [],
          next: null,
        });
      }
      if (url === `/api/libraries/LIB01/admin/tasks/2/${OP_PENDING}`) {
        return jsonResponse(404, { error: 'task_not_found' });
      }
      if (url === '/api/libraries/LIB01/admin/library/rescan' && init?.method === 'POST') {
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

    // Pending intent section is visible after simulated reload
    await waitFor(() => {
      expect(screen.getByText('待核对意图（结果未知）')).toBeInTheDocument();
      expect(screen.getByText(OP_PENDING)).toBeInTheDocument();
    });

    // Dismiss button is disabled until server confirms 404
    const removeBtn = screen.getByRole('button', { name: /移\s*除/ });
    expect(removeBtn).toBeDisabled();

    // Query status -> server returns 404 -> remove button becomes enabled
    await user.click(screen.getByRole('button', { name: /查询状态/ }));
    await waitFor(() => {
      expect(screen.getByRole('button', { name: /移\s*除/ })).toBeEnabled();
    });

    // Retry with exact same operation UUID and canonical JSON body
    await user.click(screen.getByRole('button', { name: /按原操作 ID 重试/ }));
    await waitFor(() => {
      expect(retriedBodies).toEqual([canonicalBody]);
      expect(screen.queryByText('待核对意图（结果未知）')).not.toBeInTheDocument();
    });
  });

  it('displays pending intents across all physical libraries with library serial column', async () => {
    const OP_OTHER_LIB = 'dddddddd-dddd-4ddd-8ddd-ddddddddddd1';
    const persisted: PendingIntent[] = [
      {
        operation: OP_PENDING,
        librarySerial: 'LIB01',
        namespace: NS1,
        epoch: 2,
        kind: 'library-rescan',
        summary: 'LIB01 重扫',
        method: 'POST',
        path: '/libraries/LIB01/admin/library/rescan',
        body: '{}',
        createdAt: '2026-12-15T04:00:00.000Z',
        status: 'result_unknown',
      },
      {
        operation: OP_OTHER_LIB,
        librarySerial: 'LIB02',
        namespace: NS2,
        epoch: 4,
        kind: 'media-move',
        summary: 'LIB02 移动磁带',
        method: 'POST',
        path: '/libraries/LIB02/admin/tapes/T00001L8/move',
        body: '{}',
        createdAt: '2026-12-15T04:01:00.000Z',
        status: 'result_unknown',
      },
    ];
    const storage = createMemoryStorage({
      [PENDING_INTENTS_STORAGE_KEY]: JSON.stringify(persisted),
    });

    global.fetch = jest.fn(async (url: string) => {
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
          items: [
            { library_serial: 'LIB01', name: 'LIB01' },
            { library_serial: 'LIB02', name: 'LIB02' },
          ],
        });
      }
      if (url === '/api/libraries/LIB01/admin/context') {
        return jsonResponse(200, {
          version: 1,
          library_serial: 'LIB01',
          namespace: NS1,
          window: { first_retained: 1, accepting: 2 },
        });
      }
      if (url.startsWith('/api/libraries/LIB01/admin/tasks?')) {
        return jsonResponse(200, {
          library_serial: 'LIB01',
          namespace: NS1,
          items: [],
          next: null,
        });
      }
      return jsonResponse(404, { error: 'not_found' });
    }) as unknown as typeof fetch;

    render(
      <LibraryProvider>
        <TaskTrackerProvider storage={storage}>
          <TasksPage />
        </TaskTrackerProvider>
      </LibraryProvider>,
    );

    await waitFor(() => {
      expect(screen.getByText('待核对意图（结果未知）')).toBeInTheDocument();
      expect(screen.getByText(OP_PENDING)).toBeInTheDocument();
      expect(screen.getByText(OP_OTHER_LIB)).toBeInTheDocument();
      expect(screen.getByText('LIB02')).toBeInTheDocument();
      expect(screen.getByText(/共 2 条本地持久化记录/)).toBeInTheDocument();
    });
  });
});
