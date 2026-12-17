import { ApiError } from '../http';
import {
  dismissPendingIntent,
  loadPendingIntents,
  PENDING_INTENTS_STORAGE_KEY,
  queryPendingIntentStatus,
  retryPendingIntent,
  submitStatefulAction,
} from '../pendingIntents';
import { buildManagementRequest } from '../tasksApi';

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
const OP = 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa';

describe('pendingIntents ledger', () => {
  const originalFetch = global.fetch;

  afterEach(() => {
    global.fetch = originalFetch;
    jest.restoreAllMocks();
  });

  it('persists intent before sending and clears it on 202 confirmation', async () => {
    const storage = createMemoryStorage();
    let persistedDuringFetch = false;

    const req = buildManagementRequest({
      library: 'LIB01',
      namespace: NS,
      epoch: 5,
      operation: OP,
      change: { kind: 'library-rescan' },
    });

    global.fetch = jest.fn(async () => {
      const saved = loadPendingIntents(storage);
      persistedDuringFetch = saved.length === 1 && saved[0].status === 'in_flight';
      return jsonResponse(202, {
        version: 1,
        library_serial: 'LIB01',
        namespace: NS,
        operation: OP,
        epoch: 5,
        request: req,
        fingerprint: 'c'.repeat(64),
        status: 'queued',
        created_at_millis: 1700000000000,
        completed_at_millis: null,
        owner_epoch: 0,
        result: null,
      });
    }) as unknown as typeof fetch;

    const outcome = await submitStatefulAction(
      {
        operation: OP,
        librarySerial: 'LIB01',
        namespace: NS,
        epoch: 5,
        kind: 'library-rescan',
        summary: '物理带库 LIB01 重新扫描',
        method: 'POST',
        path: '/libraries/LIB01/admin/library/rescan',
        body: req,
      },
      storage,
    );

    expect(persistedDuringFetch).toBe(true);
    expect(outcome.outcome).toBe('confirmed');
    expect(loadPendingIntents(storage)).toEqual([]);
  });

  it('persists result_unknown on network disconnect/timeout, survives reload, and retries with exact same UUID and canonical JSON body', async () => {
    const storage = createMemoryStorage();
    const req = buildManagementRequest({
      library: 'LIB01',
      namespace: NS,
      epoch: 5,
      operation: OP,
      change: { kind: 'library-rescan' },
    });

    const sentBodies: string[] = [];
    let attempt = 0;

    global.fetch = jest.fn(async (_url: string, init?: RequestInit) => {
      attempt += 1;
      sentBodies.push(String(init?.body ?? ''));
      if (attempt === 1) {
        throw new TypeError('Failed to fetch');
      }
      return jsonResponse(202, {
        version: 1,
        library_serial: 'LIB01',
        namespace: NS,
        operation: OP,
        epoch: 5,
        request: req,
        fingerprint: 'd'.repeat(64),
        status: 'queued',
        created_at_millis: 1700000000000,
        completed_at_millis: null,
        owner_epoch: 0,
        result: null,
      });
    }) as unknown as typeof fetch;

    const first = await submitStatefulAction(
      {
        operation: OP,
        librarySerial: 'LIB01',
        namespace: NS,
        epoch: 5,
        kind: 'library-rescan',
        summary: '重新扫描 LIB01',
        method: 'POST',
        path: '/libraries/LIB01/admin/library/rescan',
        body: req,
      },
      storage,
    );

    expect(first.outcome).toBe('unknown');

    // Simulate page reload by reading directly from raw Storage
    const rawSaved = storage.getItem(PENDING_INTENTS_STORAGE_KEY);
    expect(rawSaved).toBeTruthy();
    const reloaded = loadPendingIntents(storage);
    expect(reloaded).toHaveLength(1);
    expect(reloaded[0]).toMatchObject({
      operation: OP,
      librarySerial: 'LIB01',
      namespace: NS,
      epoch: 5,
      status: 'result_unknown',
    });

    // Idempotent retry using reloaded intent
    const retried = await retryPendingIntent(reloaded[0], storage);
    expect(retried.outcome).toBe('confirmed');
    expect(sentBodies).toHaveLength(2);
    expect(sentBodies[1]).toBe(sentBodies[0]);
    expect(sentBodies[1]).toContain(`"operation":"${OP}"`);
    expect(loadPendingIntents(storage)).toEqual([]);
  });

  it('removes intent and rethrows on definite 4xx rejection (e.g., 405 read_only)', async () => {
    const storage = createMemoryStorage();
    const req = buildManagementRequest({
      library: 'LIB01',
      namespace: NS,
      epoch: 5,
      operation: OP,
      change: { kind: 'library-rescan' },
    });

    global.fetch = jest.fn(async () =>
      jsonResponse(405, { error: 'read_only', detail: '当前节点只读' }),
    ) as unknown as typeof fetch;

    await expect(
      submitStatefulAction(
        {
          operation: OP,
          librarySerial: 'LIB01',
          namespace: NS,
          epoch: 5,
          kind: 'library-rescan',
          summary: '重新扫描 LIB01',
          method: 'POST',
          path: '/libraries/LIB01/admin/library/rescan',
          body: req,
        },
        storage,
      ),
    ).rejects.toBeInstanceOf(ApiError);

    expect(loadPendingIntents(storage)).toEqual([]);
  });

  it('auto-removes pending intent when status query confirms terminal task, and enables explicit dismiss on 404', async () => {
    const storage = createMemoryStorage();
    const req = buildManagementRequest({
      library: 'LIB01',
      namespace: NS,
      epoch: 5,
      operation: OP,
      change: { kind: 'library-rescan' },
    });

    // First fail with 503 to leave result_unknown in storage
    global.fetch = jest.fn(async () =>
      jsonResponse(503, { error: 'catalog_unavailable', detail: 'FDB 暂不可用' }),
    ) as unknown as typeof fetch;

    await submitStatefulAction(
      {
        operation: OP,
        librarySerial: 'LIB01',
        namespace: NS,
        epoch: 5,
        kind: 'library-rescan',
        summary: '重新扫描 LIB01',
        method: 'POST',
        path: '/libraries/LIB01/admin/library/rescan',
        body: req,
      },
      storage,
    );

    const [intent] = loadPendingIntents(storage);
    expect(intent.status).toBe('result_unknown');

    // Case A: Server returns 404 (confirmed never admitted) -> kept with serverNotFound=true until explicit dismiss
    global.fetch = jest.fn(async () =>
      jsonResponse(404, { error: 'task_not_found' }),
    ) as unknown as typeof fetch;

    const notFoundResult = await queryPendingIntentStatus(intent, storage);
    expect(notFoundResult.state).toBe('not_found');
    const after404 = loadPendingIntents(storage);
    expect(after404).toHaveLength(1);
    expect(after404[0].serverNotFound).toBe(true);

    // Explicit dismiss removes it
    dismissPendingIntent(OP, storage);
    expect(loadPendingIntents(storage)).toEqual([]);

    // Case B: Re-seed intent, then server returns terminal task -> auto-removed
    global.fetch = jest.fn(async () => {
      throw new Error('timeout');
    }) as unknown as typeof fetch;
    await submitStatefulAction(
      {
        operation: OP,
        librarySerial: 'LIB01',
        namespace: NS,
        epoch: 5,
        kind: 'library-rescan',
        summary: '重新扫描 LIB01',
        method: 'POST',
        path: '/libraries/LIB01/admin/library/rescan',
        body: req,
      },
      storage,
    );
    const [reseeded] = loadPendingIntents(storage);

    global.fetch = jest.fn(async () =>
      jsonResponse(200, {
        version: 1,
        library_serial: 'LIB01',
        namespace: NS,
        operation: OP,
        epoch: 5,
        request: req,
        fingerprint: 'e'.repeat(64),
        status: 'succeeded',
        created_at_millis: 1700000000000,
        completed_at_millis: 1700000005000,
        owner_epoch: 1,
        result: { ok: true },
      }),
    ) as unknown as typeof fetch;

    const terminalResult = await queryPendingIntentStatus(reseeded, storage);
    expect(terminalResult.state).toBe('terminal');
    expect(loadPendingIntents(storage)).toEqual([]);
  });

  it('keeps active non-terminal intents in Storage on status query and removes only when terminal', async () => {
    const storage = createMemoryStorage();
    const req = buildManagementRequest({
      library: 'LIB01',
      namespace: NS,
      epoch: 5,
      operation: OP,
      change: { kind: 'library-rescan' },
    });

    // Seed unknown intent
    global.fetch = jest.fn(async () => {
      throw new TypeError('Failed to fetch');
    }) as unknown as typeof fetch;
    await submitStatefulAction(
      {
        operation: OP,
        librarySerial: 'LIB01',
        namespace: NS,
        epoch: 5,
        kind: 'library-rescan',
        summary: '重新扫描 LIB01',
        method: 'POST',
        path: '/libraries/LIB01/admin/library/rescan',
        body: req,
      },
      storage,
    );

    const [intent] = loadPendingIntents(storage);

    // Task still running -> MUST remain in storage
    global.fetch = jest.fn(async () =>
      jsonResponse(200, {
        version: 1,
        library_serial: 'LIB01',
        namespace: NS,
        operation: OP,
        epoch: 5,
        request: req,
        fingerprint: 'e'.repeat(64),
        status: 'running',
        created_at_millis: 1700000000000,
        completed_at_millis: null,
        owner_epoch: 1,
        result: null,
      }),
    ) as unknown as typeof fetch;

    const activeRes = await queryPendingIntentStatus(intent, storage);
    expect(activeRes.state).toBe('active');
    expect(loadPendingIntents(storage)).toHaveLength(1);

    // Non-task handoff releasing -> MUST remain in storage; released -> removed
    const handoffIntent = {
      ...intent,
      operation: 'bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb',
      kind: 'library-handoff-release',
      statusPath: '/libraries/LIB01/admin/handoff/bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb',
    };
    storage.setItem(PENDING_INTENTS_STORAGE_KEY, JSON.stringify([handoffIntent]));

    global.fetch = jest.fn(async () =>
      jsonResponse(200, { phase: 'releasing', operation: handoffIntent.operation, library_serial: 'LIB01', namespace: NS }),
    ) as unknown as typeof fetch;
    const releasingRes = await queryPendingIntentStatus(handoffIntent, storage);
    expect(releasingRes.state).toBe('active');
    expect(loadPendingIntents(storage)).toHaveLength(1);

    global.fetch = jest.fn(async () =>
      jsonResponse(200, { phase: 'released', operation: handoffIntent.operation, library_serial: 'LIB01', namespace: NS }),
    ) as unknown as typeof fetch;
    const releasedRes = await queryPendingIntentStatus(handoffIntent, storage);
    expect(releasedRes.state).toBe('terminal');
    expect(loadPendingIntents(storage)).toEqual([]);
  });

  it('保留非匹配回执和未知请求重试被拒绝的原操作', async () => {
    const storage = createMemoryStorage();
    const params = {
      operation: OP, librarySerial: 'LIB01', namespace: NS, epoch: 5,
      kind: 'library-rescan', summary: '盘点', method: 'POST' as const,
      path: '/libraries/LIB01/admin/library/rescan',
      body: buildManagementRequest({
        library: 'LIB01', namespace: NS, epoch: 5, operation: OP, change: { kind: 'library-rescan' },
      }),
    };
    global.fetch = jest.fn(async () => jsonResponse(202, {
      library_serial: 'LIB01', namespace: NS, epoch: 5, operation: 'different', status: 'queued',
    })) as unknown as typeof fetch;
    expect((await submitStatefulAction(params, storage)).outcome).toBe('unknown');
    const [saved] = loadPendingIntents(storage);
    for (const status of [409, 429]) {
      global.fetch = jest.fn(async () => jsonResponse(status, { error: 'request_conflict' })) as unknown as typeof fetch;
      expect((await retryPendingIntent(saved, storage)).outcome).toBe('unknown');
      expect(loadPendingIntents(storage)[0].body).toBe(saved.body);
    }
    global.fetch = jest.fn(async () => jsonResponse(404, { error: 'library_not_found' })) as unknown as typeof fetch;
    expect((await queryPendingIntentStatus(saved, storage)).state).toBe('unknown');
    expect(loadPendingIntents(storage)[0].serverNotFound).toBeFalsy();
  });

  it.each([false, undefined])('删除回执的 deleted 为 %s 时保留原请求', async (deleted) => {
    const storage = createMemoryStorage();
    global.fetch = jest.fn(async () => jsonResponse(200, {
      library_serial: 'LIB01', namespace: NS, operation: OP, deleted,
      logical_library: { id: 'target' },
    })) as unknown as typeof fetch;
    const result = await submitStatefulAction({
      method: 'DELETE', operation: OP, librarySerial: 'LIB01', namespace: NS,
      kind: 'logical-library-delete', summary: '删除', path: '/libraries/LIB01/admin/logical-libraries/target',
      body: { operation: OP, replacement: null, revision: 2 },
    }, storage);
    expect(result.outcome).toBe('unknown');
    expect(loadPendingIntents(storage)).toHaveLength(1);
  });

  it('首次 POST 在途时，404 不允许移除，受理后继续保留移动占用', async () => {
    const storage = createMemoryStorage();
    let finish!: (response: ReturnType<typeof jsonResponse>) => void;
    const response = new Promise<ReturnType<typeof jsonResponse>>((resolve) => { finish = resolve; });
    global.fetch = jest.fn().mockReturnValueOnce(response)
      .mockResolvedValueOnce(jsonResponse(404, { error: 'task_not_found' })) as unknown as typeof fetch;
    const submit = submitStatefulAction({
      operation: OP, librarySerial: 'LIB01', namespace: NS, epoch: 5,
      kind: 'media-move', summary: '移动', method: 'POST', path: '/move',
      body: { change: { kind: 'media-move', barcode: 'A00001L8' } },
    }, storage);
    const [inFlight] = loadPendingIntents(storage);
    expect((await queryPendingIntentStatus(inFlight, storage)).state).toBe('unknown');
    dismissPendingIntent(OP, storage);
    expect(loadPendingIntents(storage)[0].status).toBe('in_flight');
    finish(jsonResponse(202, {
      library_serial: 'LIB01', namespace: NS, epoch: 5, operation: OP, status: 'running',
    }));
    expect((await submit).outcome).toBe('confirmed');
    expect(loadPendingIntents(storage)[0].status).toBe('accepted');
    await expect(retryPendingIntent(inFlight, storage)).rejects.toThrow('任务已受理');
  });

  it('交还收到相同编号的接管阶段回执时保留原请求', async () => {
    const storage = createMemoryStorage();
    global.fetch = jest.fn(async () => jsonResponse(200, {
      library_serial: 'LIB01', namespace: NS, operation: OP, phase: 'online', release: 'old',
    })) as unknown as typeof fetch;
    const result = await submitStatefulAction({
      operation: OP, librarySerial: 'LIB01', namespace: NS, kind: 'library-handoff-release',
      method: 'PUT', path: '/handoff', summary: '交还', body: { action: 'release' },
    }, storage);
    expect(result.outcome).toBe('unknown');
    expect(loadPendingIntents(storage)).toHaveLength(1);
  });

  it('catches Storage errors and reports persistenceError on unknown outcome', async () => {
    const brokenStorage: Storage = {
      length: 0,
      clear: () => {},
      key: () => null,
      getItem: () => {
        throw new Error('SecurityError');
      },
      setItem: () => {
        throw new Error('QuotaExceededError');
      },
      removeItem: () => {
        throw new Error('SecurityError');
      },
    };

    global.fetch = jest.fn(async () => {
      throw new TypeError('Failed to fetch');
    }) as unknown as typeof fetch;

    const outcome = await submitStatefulAction(
      {
        operation: OP,
        librarySerial: 'LIB01',
        namespace: NS,
        epoch: 5,
        kind: 'library-rescan',
        summary: '重新扫描 LIB01',
        method: 'POST',
        path: '/libraries/LIB01/admin/library/rescan',
        body: { a: 1 },
      },
      brokenStorage,
    );

    expect(outcome.outcome).toBe('unknown');
    if (outcome.outcome === 'unknown') {
      expect(outcome.persistenceError).toContain('QuotaExceededError');
      expect(outcome.intent.operation).toBe(OP);
    }
    expect(loadPendingIntents(brokenStorage)).toEqual([]);
  });
});
