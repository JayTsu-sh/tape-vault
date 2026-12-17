import React from 'react';
import { act, render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import {
  MAX_CONSECUTIVE_POLL_FAILURES,
  TASK_POLL_INTERVAL_MS,
  TaskTrackerProvider,
  useTaskTracker,
} from '../TaskTrackerContext';
import { PENDING_INTENTS_STORAGE_KEY } from '@/services/pendingIntents';
import { buildManagementRequest } from '@/services/tasksApi';
import type { ManagementTask } from '@/services/tasksApi';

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
const OP = '33333333-3333-4333-8333-333333333333';

function makeTask(status: ManagementTask['status']): ManagementTask {
  return {
    version: 1,
    library_serial: 'LIB01',
    namespace: NS,
    operation: OP,
    epoch: 2,
    request: buildManagementRequest({
      library: 'LIB01',
      namespace: NS,
      epoch: 2,
      operation: OP,
      change: { kind: 'library-rescan' },
    }),
    fingerprint: 'f'.repeat(64),
    status,
    created_at_millis: 1700000000000,
    completed_at_millis: status === 'succeeded' || status === 'failed' || status === 'cancelled' ? 1700000009000 : null,
    owner_epoch: status === 'queued' ? 0 : 1,
    result: status === 'succeeded' ? { ok: true } : null,
  };
}

const Harness: React.FC = () => {
  const { activeCount, trackedTasks, pendingIntents, submitManagedMutation, retryIntent } =
    useTaskTracker();

  const submitRescan = () => {
    const req = buildManagementRequest({
      library: 'LIB01',
      namespace: NS,
      epoch: 2,
      operation: OP,
      change: { kind: 'library-rescan' },
    });
    void submitManagedMutation({
      operation: OP,
      librarySerial: 'LIB01',
      namespace: NS,
      epoch: 2,
      kind: 'library-rescan',
      summary: '重新扫描 LIB01',
      method: 'POST',
      path: '/libraries/LIB01/admin/library/rescan',
      body: req,
    });
  };

  return (
    <div>
      <button type="button" onClick={submitRescan}>
        submit-rescan
      </button>
      {pendingIntents.map((intent) => (
        <button
          key={intent.operation}
          type="button"
          onClick={() => void retryIntent(intent)}
        >
          retry-{intent.operation}
        </button>
      ))}
      <div data-testid="active-count">{activeCount}</div>
      <div data-testid="pending-count">{pendingIntents.length}</div>
      <div data-testid="task-status">{trackedTasks[0]?.status ?? 'none'}</div>
    </div>
  );
};

describe('TaskTrackerContext', () => {
  const originalFetch = global.fetch;

  beforeEach(() => {
    jest.useFakeTimers();
  });

  afterEach(() => {
    jest.useRealTimers();
    global.fetch = originalFetch;
    jest.restoreAllMocks();
  });

  it('polls active tasks every 3 seconds and stops polling automatically after reaching terminal state', async () => {
    const storage = createMemoryStorage();
    let pollCount = 0;

    global.fetch = jest.fn(async (url: string) => {
      if (url.endsWith('/library/rescan')) {
        return jsonResponse(202, makeTask('queued'));
      }
      if (url.endsWith(`/admin/tasks/2/${OP}`)) {
        pollCount += 1;
        if (pollCount === 1) {
          return jsonResponse(200, makeTask('running'));
        }
        return jsonResponse(200, makeTask('succeeded'));
      }
      return jsonResponse(404, { error: 'not_found' });
    }) as unknown as typeof fetch;

    const user = userEvent.setup({ advanceTimers: jest.advanceTimersByTime });

    render(
      <TaskTrackerProvider storage={storage}>
        <Harness />
      </TaskTrackerProvider>,
    );

    await user.click(screen.getByText('submit-rescan'));

    await waitFor(() => {
      expect(screen.getByTestId('active-count')).toHaveTextContent('1');
      expect(screen.getByTestId('task-status')).toHaveTextContent('queued');
    });

    // Advance 3s -> first poll transitions queued -> running
    await act(async () => {
      jest.advanceTimersByTime(TASK_POLL_INTERVAL_MS);
    });
    await waitFor(() => {
      expect(pollCount).toBe(1);
      expect(screen.getByTestId('task-status')).toHaveTextContent('running');
      expect(screen.getByTestId('active-count')).toHaveTextContent('1');
    });

    // Advance another 3s -> second poll transitions running -> succeeded
    await act(async () => {
      jest.advanceTimersByTime(TASK_POLL_INTERVAL_MS);
    });
    await waitFor(() => {
      expect(pollCount).toBe(2);
      expect(screen.getByTestId('task-status')).toHaveTextContent('succeeded');
      expect(screen.getByTestId('active-count')).toHaveTextContent('0');
    });

    // Advance 9s more -> polling MUST have stopped
    await act(async () => {
      jest.advanceTimersByTime(TASK_POLL_INTERVAL_MS * 3);
    });
    expect(pollCount).toBe(2);
  });

  it('tracks pending intents on network error and retries with exact same operation UUID', async () => {
    const storage = createMemoryStorage();
    const sentBodies: string[] = [];
    let calls = 0;

    global.fetch = jest.fn(async (url: string, init?: RequestInit) => {
      if (url.endsWith('/library/rescan')) {
        calls += 1;
        sentBodies.push(String(init?.body ?? ''));
        if (calls === 1) {
          throw new TypeError('Network disconnected');
        }
        return jsonResponse(202, makeTask('queued'));
      }
      return jsonResponse(200, makeTask('succeeded'));
    }) as unknown as typeof fetch;

    const user = userEvent.setup({ advanceTimers: jest.advanceTimersByTime });

    render(
      <TaskTrackerProvider storage={storage}>
        <Harness />
      </TaskTrackerProvider>,
    );

    await user.click(screen.getByText('submit-rescan'));

    await waitFor(() => {
      expect(screen.getByTestId('pending-count')).toHaveTextContent('1');
      expect(screen.getByTestId('active-count')).toHaveTextContent('0');
    });

    await user.click(screen.getByText(`retry-${OP}`));

    await waitFor(() => {
      expect(screen.getByTestId('pending-count')).toHaveTextContent('0');
      expect(screen.getByTestId('active-count')).toHaveTextContent('1');
    });

    expect(sentBodies).toHaveLength(2);
    expect(sentBodies[1]).toBe(sentBodies[0]);
  });

  it('stops polling immediately on permanent 404 error', async () => {
    const storage = createMemoryStorage();
    let pollCount = 0;

    global.fetch = jest.fn(async (url: string) => {
      if (url.endsWith('/library/rescan')) {
        return jsonResponse(202, makeTask('queued'));
      }
      if (url.endsWith(`/admin/tasks/2/${OP}`)) {
        pollCount += 1;
        return jsonResponse(404, { error: 'task_not_found', detail: '任务不存在' });
      }
      return jsonResponse(404, { error: 'not_found' });
    }) as unknown as typeof fetch;

    const user = userEvent.setup({ advanceTimers: jest.advanceTimersByTime });

    render(
      <TaskTrackerProvider storage={storage}>
        <Harness />
      </TaskTrackerProvider>,
    );

    await user.click(screen.getByText('submit-rescan'));
    await waitFor(() => {
      expect(screen.getByTestId('active-count')).toHaveTextContent('1');
    });

    await act(async () => {
      jest.advanceTimersByTime(TASK_POLL_INTERVAL_MS);
    });
    await waitFor(() => {
      expect(pollCount).toBe(1);
    });

    // Advance several more intervals -> MUST NOT poll again after permanent 404
    await act(async () => {
      jest.advanceTimersByTime(TASK_POLL_INTERVAL_MS * 5);
    });
    expect(pollCount).toBe(1);
  });

  it('applies backoff and stops polling after MAX_CONSECUTIVE_POLL_FAILURES transient errors', async () => {
    const storage = createMemoryStorage();
    let pollCount = 0;

    global.fetch = jest.fn(async (url: string) => {
      if (url.endsWith('/library/rescan')) {
        return jsonResponse(202, makeTask('queued'));
      }
      if (url.endsWith(`/admin/tasks/2/${OP}`)) {
        pollCount += 1;
        return jsonResponse(503, { error: 'unavailable', detail: '后端暂不可用' });
      }
      return jsonResponse(404, { error: 'not_found' });
    }) as unknown as typeof fetch;

    const user = userEvent.setup({ advanceTimers: jest.advanceTimersByTime });

    render(
      <TaskTrackerProvider storage={storage}>
        <Harness />
      </TaskTrackerProvider>,
    );

    await user.click(screen.getByText('submit-rescan'));
    await waitFor(() => {
      expect(screen.getByTestId('active-count')).toHaveTextContent('1');
    });

    // Advance time generously to exhaust backoff + cap (5 failures max)
    for (let i = 0; i < 40; i += 1) {
      await act(async () => {
        jest.advanceTimersByTime(TASK_POLL_INTERVAL_MS);
      });
    }

    expect(pollCount).toBe(MAX_CONSECUTIVE_POLL_FAILURES);

    // Further time MUST NOT trigger additional polls
    for (let i = 0; i < 20; i += 1) {
      await act(async () => {
        jest.advanceTimersByTime(TASK_POLL_INTERVAL_MS);
      });
    }
    expect(pollCount).toBe(MAX_CONSECUTIVE_POLL_FAILURES);
  });
});

it('自动轮询回执不匹配时保留另一操作的待确认记录', async () => {
  const originalFetch = global.fetch;
  jest.useFakeTimers();
  const storage = createMemoryStorage();
  const other = { operation: 'other', librarySerial: 'LIB01', namespace: NS, path: '/original', body: '{}' };
  storage.setItem(PENDING_INTENTS_STORAGE_KEY, JSON.stringify([other]));
  global.fetch = jest.fn(async () => jsonResponse(200, { ...makeTask('succeeded'), operation: other.operation })) as unknown as typeof fetch;
  let tracker: ReturnType<typeof useTaskTracker> | undefined;
  function Capture() {
    tracker = useTaskTracker();
    return null;
  }
  const view = render(<TaskTrackerProvider storage={storage}><Capture /></TaskTrackerProvider>);
  try {
    act(() => tracker!.trackTask(makeTask('running'), { silent: true }));
    await act(async () => { await jest.advanceTimersByTimeAsync(TASK_POLL_INTERVAL_MS); });
    expect(tracker!.activeTasks.map((task) => task.operation)).toEqual([OP]);
    expect(tracker!.pendingIntents.map((intent) => intent.operation)).toEqual(['other']);
    act(() => tracker!.observeTask(makeTask('succeeded')));
    expect(tracker!.activeTasks).toHaveLength(0);
  } finally {
    view.unmount();
    jest.useRealTimers();
    global.fetch = originalFetch;
  }
});

it('后续操作成功时仍拦截仅在内存保存的未知移动', async () => {
  const originalFetch = global.fetch;
  const storage = createMemoryStorage();
  storage.setItem = () => { throw Error('QuotaExceeded'); };
  const destination = 'ieslot';
  const move = (operation: string, barcode: string) => ({
    operation, librarySerial: 'LIB01', namespace: NS, epoch: 2, kind: 'media-move',
    summary: '移动', method: 'POST' as const, path: '/move',
    body: buildManagementRequest({ library: 'LIB01', namespace: NS, epoch: 2, operation,
      change: { kind: 'media-move', barcode, destination } }),
  });
  const fetchMock = jest.fn()
    .mockResolvedValueOnce(jsonResponse(502, { error: 'unavailable' }))
    .mockResolvedValueOnce(jsonResponse(200, { ...makeTask('succeeded'), operation: 'second' }));
  global.fetch = fetchMock as unknown as typeof fetch;
  let tracker: ReturnType<typeof useTaskTracker> | undefined;
  function Capture() {
    tracker = useTaskTracker();
    return null;
  }
  const view = render(<TaskTrackerProvider storage={storage}><Capture /></TaskTrackerProvider>);
  try {
    await act(async () => { await tracker!.submitManagedMutation(move(OP, 'T1')); });
    await act(async () => { await tracker!.submitManagedMutation(move('second', 'T2')); });
    expect(tracker!.pendingIntents.map((intent) => intent.operation)).toEqual([OP]);
    await expect(tracker!.submitManagedMutation(move('third', 'T1'))).rejects.toThrow('未结束');
    expect(fetchMock).toHaveBeenCalledTimes(2);
  } finally {
    view.unmount();
    global.fetch = originalFetch;
  }
});

it('另一个跟踪器会恢复已受理的移动并拦截同一磁带的新操作', async () => {
  const originalFetch = global.fetch;
  const storage = createMemoryStorage();
  const request = {
    operation: OP, librarySerial: 'LIB01', namespace: NS, epoch: 2,
    kind: 'media-move', summary: '移动', method: 'POST' as const, path: '/move',
    body: buildManagementRequest({
      library: 'LIB01', namespace: NS, epoch: 2, operation: OP,
      change: { kind: 'media-move', barcode: 'T1', destination: 'ieslot' },
    }),
  };
  const task = { ...makeTask('running'), request: request.body };
  const fetchMock = jest.fn(async () => jsonResponse(202, task));
  global.fetch = fetchMock as unknown as typeof fetch;
  let first: ReturnType<typeof useTaskTracker> | undefined;
  let second: ReturnType<typeof useTaskTracker> | undefined;
  function First() { first = useTaskTracker(); return null; }
  function Second() { second = useTaskTracker(); return null; }
  const view = render(<TaskTrackerProvider storage={storage}><First /></TaskTrackerProvider>);
  try {
    await act(async () => { await first!.submitManagedMutation(request); });
    const other = render(<TaskTrackerProvider storage={storage}><Second /></TaskTrackerProvider>);
    try {
      expect(second!.activeTasks.map((entry) => entry.operation)).toEqual([OP]);
      await expect(second!.submitManagedMutation({
        ...request, operation: 'second', body: { ...request.body, operation: 'second' },
      })).rejects.toThrow('未结束');
      expect(fetchMock).toHaveBeenCalledTimes(1);
    } finally { other.unmount(); }
  } finally {
    view.unmount();
    global.fetch = originalFetch;
  }
});
