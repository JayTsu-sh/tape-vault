import {
  admitManagementRequest,
  buildManagementRequest,
  cancelTask,
  extractReliableProgressPercent,
  extractTaskBlockingReason,
  extractTaskStageText,
  extractTaskTarget,
  getTask,
  getTaskKindLabel,
  isTerminalTaskStatus,
  isWaitingForSharedIe,
  listTasks,
  prepareManagementRequest,
} from '../tasksApi';
import type { ManagementTask } from '../tasksApi';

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
const OP = '22222222-2222-4222-8222-222222222222';
const LL = '33333333-3333-4333-8333-333333333333';

describe('tasksApi', () => {
  const originalFetch = global.fetch;

  afterEach(() => {
    global.fetch = originalFetch;
    jest.restoreAllMocks();
  });

  it('builds a ManagementRequest envelope with exact 6 fields and version=1', () => {
    const req = buildManagementRequest({
      library: 'LIB01',
      namespace: NS,
      epoch: 3,
      operation: OP,
      change: { kind: 'library-rescan' },
    });

    expect(req).toEqual({
      version: 1,
      library: 'LIB01',
      namespace: NS,
      epoch: 3,
      operation: OP,
      change: { kind: 'library-rescan' },
    });

    const autoOpReq = buildManagementRequest({
      library: 'LIB01',
      namespace: NS,
      epoch: 3,
      change: { kind: 'library-rescan' },
    });
    expect(autoOpReq.operation).toMatch(
      /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/,
    );
  });

  it('lists tasks with fixed limit=100, optional after cursor, and namespace header', async () => {
    const fetchMock = jest.fn(async () =>
      jsonResponse(200, {
        library_serial: 'LIB01',
        namespace: NS,
        items: [],
        next: 'cursor-page-2',
      }),
    );
    global.fetch = fetchMock as unknown as typeof fetch;

    const page1 = await listTasks('LIB01', NS);
    expect(page1.next).toBe('cursor-page-2');
    expect(fetchMock).toHaveBeenNthCalledWith(
      1,
      '/api/libraries/LIB01/admin/tasks?limit=100',
      expect.objectContaining({
        method: 'GET',
        headers: expect.objectContaining({
          'x-tapers-catalog-namespace': NS,
        }),
      }),
    );

    await listTasks('LIB01', NS, 'cursor-page-2');
    expect(fetchMock).toHaveBeenNthCalledWith(
      2,
      '/api/libraries/LIB01/admin/tasks?limit=100&after=cursor-page-2',
      expect.objectContaining({
        method: 'GET',
        headers: expect.objectContaining({
          'x-tapers-catalog-namespace': NS,
        }),
      }),
    );
  });

  it('fetches single task and cancels queued task with namespace header', async () => {
    const taskPayload = {
      version: 1,
      library_serial: 'LIB01',
      namespace: NS,
      operation: OP,
      epoch: 2,
      request: {
        version: 1,
        library: 'LIB01',
        namespace: NS,
        epoch: 2,
        operation: OP,
        change: { kind: 'library-rescan' },
      },
      fingerprint: 'a'.repeat(64),
      status: 'cancelled',
      created_at_millis: 1700000000000,
      completed_at_millis: 1700000001000,
      owner_epoch: 1,
      result: { cancelled: true },
    };

    const fetchMock = jest.fn(async () => jsonResponse(200, taskPayload));
    global.fetch = fetchMock as unknown as typeof fetch;

    const fetched = await getTask('LIB01', NS, 2, OP);
    expect(fetched.operation).toBe(OP);
    expect(fetchMock).toHaveBeenNthCalledWith(
      1,
      `/api/libraries/LIB01/admin/tasks/2/${OP}`,
      expect.objectContaining({
        method: 'GET',
        headers: expect.objectContaining({ 'x-tapers-catalog-namespace': NS }),
      }),
    );

    const cancelled = await cancelTask('LIB01', NS, 2, OP);
    expect(cancelled.status).toBe('cancelled');
    expect(fetchMock).toHaveBeenNthCalledWith(
      2,
      `/api/libraries/LIB01/admin/tasks/2/${OP}/cancel`,
      expect.objectContaining({
        method: 'POST',
        headers: expect.objectContaining({ 'x-tapers-catalog-namespace': NS }),
      }),
    );
  });

  it('sends canonical JSON for prepareManagementRequest and admitManagementRequest', async () => {
    const req = buildManagementRequest({
      library: 'LIB01',
      namespace: NS,
      epoch: 4,
      operation: OP,
      change: { kind: 'drive', serial: 'DRV1', revision: 0, patch: { role: 'mr', enabled: true } },
    });

    const expectedCanonical =
      `{"change":{"kind":"drive","patch":{"enabled":true,"role":"mr"},"revision":0,"serial":"DRV1"},"epoch":4,"library":"LIB01","namespace":"${NS}","operation":"${OP}","version":1}`;

    const fetchMock = jest.fn(async (url: string) => {
      if (url.endsWith('/requests/prepare')) {
        return jsonResponse(200, { library_serial: 'LIB01', namespace: NS, request: req });
      }
      return jsonResponse(202, {
        version: 1,
        library_serial: 'LIB01',
        namespace: NS,
        operation: OP,
        epoch: 4,
        request: req,
        fingerprint: 'b'.repeat(64),
        status: 'queued',
        created_at_millis: 1700000000000,
        completed_at_millis: null,
        owner_epoch: 0,
        result: null,
      });
    });
    global.fetch = fetchMock as unknown as typeof fetch;

    await prepareManagementRequest('LIB01', NS, req, LL);
    expect(fetchMock).toHaveBeenNthCalledWith(
      1,
      '/api/libraries/LIB01/admin/requests/prepare',
      expect.objectContaining({
        method: 'POST',
        body: expectedCanonical,
        headers: expect.objectContaining({
          'x-tapers-catalog-namespace': NS,
          'x-tapers-logical-library': LL,
          'Content-Type': 'application/json',
        }),
      }),
    );

    const admitted = await admitManagementRequest('LIB01', NS, req);
    expect(admitted.status).toBe(202);
    expect(admitted.data.status).toBe('queued');
    expect(fetchMock).toHaveBeenNthCalledWith(
      2,
      '/api/libraries/LIB01/admin/requests',
      expect.objectContaining({
        method: 'POST',
        body: expectedCanonical,
      }),
    );
  });

  it('classifies terminal task statuses accurately', () => {
    expect(isTerminalTaskStatus('queued')).toBe(false);
    expect(isTerminalTaskStatus('running')).toBe(false);
    expect(isTerminalTaskStatus('succeeded')).toBe(true);
    expect(isTerminalTaskStatus('failed')).toBe(true);
    expect(isTerminalTaskStatus('cancelled')).toBe(true);
  });

  it('extracts Chinese kind labels, target objects, reliable progress only, and shared I/E waiting signals (AC11, AC14)', () => {
    expect(getTaskKindLabel('media-move')).toBe('移动磁带');
    expect(getTaskKindLabel('library-rescan')).toBe('重新盘点');
    expect(getTaskKindLabel('unknown-internal-op')).toBe('管理操作');

    const waitingTask: ManagementTask = {
      version: 1,
      library_serial: 'LIB-A',
      namespace: NS,
      operation: OP,
      epoch: 3,
      request: buildManagementRequest({
        library: 'LIB-A',
        namespace: NS,
        epoch: 3,
        operation: OP,
        change: { kind: 'media-move', barcode: 'AA005L8', destination: 'ieslot' },
      }),
      fingerprint: 'a'.repeat(64),
      status: 'running',
      created_at_millis: 1700000000000,
      completed_at_millis: null,
      owner_epoch: 1,
      result: null,
      stage: '等待可用位置',
      blocking_reason: '库 A 的共享进出口暂无空位',
      waiting_shared_ie: true,
    };

    expect(extractTaskTarget(waitingTask)).toBe('AA005L8');
    // No reliable numeric progress -> must return null (AC11)
    expect(extractReliableProgressPercent(waitingTask)).toBeNull();
    expect(extractTaskStageText(waitingTask)).toBe('等待可用位置');
    expect(extractTaskBlockingReason(waitingTask)).toBe('库 A 的共享进出口暂无空位');
    expect(isWaitingForSharedIe(waitingTask)).toBe(true);

    // Explicit percent in [0, 100] -> returns rounded percentage
    const withPercent: ManagementTask = {
      ...waitingTask,
      progress: { percent: 62.6 },
    };
    expect(extractReliableProgressPercent(withPercent)).toBe(63);

    // Explicit completed/total -> returns percentage
    const withRatio: ManagementTask = {
      ...waitingTask,
      progress: { completed: 3, total: 4 },
    };
    expect(extractReliableProgressPercent(withRatio)).toBe(75);

    // Invalid / zero denominator -> null
    const invalidRatio: ManagementTask = {
      ...waitingTask,
      progress: { completed: 1, total: 0 },
    };
    expect(extractReliableProgressPercent(invalidRatio)).toBeNull();
  });
});

it('单任务查询拒绝另一任务的成功回执', async () => {
  const original = global.fetch;
  global.fetch = jest.fn(async () => jsonResponse(200, {
    library_serial: 'LIB01', namespace: NS, epoch: 2, operation: 'different', status: 'succeeded',
  })) as unknown as typeof fetch;
  try {
    await expect(getTask('LIB01', NS, 2, OP)).rejects.toThrow('任务回执与原查询身份不符');
  } finally {
    global.fetch = original;
  }
});
