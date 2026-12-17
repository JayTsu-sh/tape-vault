import {
  buildDeletePoolRequest,
  buildUpdatePoolRequest,
  computePoolCapacityStats,
  computePoolDiff,
  createPool,
  deletePool,
  getPool,
  getPoolCreateStatus,
  getReplicatedPool,
  isPoolCreateStatusResponse,
  isTerminalPoolCreateStatus,
  listLogicalLibraryOptions,
  listPools,
  listPoolsAcrossLibraries,
  listPoolTapesSummary,
  previewCreatePool,
  updatePool,
} from '../poolsApi';
import type { PoolPolicy, PoolRecord } from '../poolsApi';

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
const LL = '22222222-2222-4222-8222-222222222222';
const POOL_ID = '33333333-3333-4333-8333-333333333333';
const OP_ID = '44444444-4444-4444-8444-444444444444';

const DEFAULT_POLICY: PoolPolicy = {
  media_restriction: 'none',
  mount_limit: 0,
  low_space_warning_enabled: true,
  low_space_warning_threshold: 0,
  no_space_warning_enabled: true,
};

const SAMPLE_POOL: PoolRecord = {
  id: POOL_ID,
  library_serial: 'LIB01',
  name: 'archive',
  file_limit: 1000000,
  revision: 2,
  created_at_millis: 1700000000000,
  created_at: '2023-11-14T22:13:20.000Z',
  policy: DEFAULT_POLICY,
};

describe('poolsApi', () => {
  const originalFetch = global.fetch;

  afterEach(() => {
    global.fetch = originalFetch;
    jest.restoreAllMocks();
  });

  it('lists pools with namespace header, optional x-tapers-logical-library header, limit and cursor', async () => {
    const fetchMock = jest.fn(async () =>
      jsonResponse(200, {
        library_serial: 'LIB01',
        namespace: NS,
        items: [SAMPLE_POOL],
        next: 'cursor-p2',
      }),
    );
    global.fetch = fetchMock as unknown as typeof fetch;

    const page1 = await listPools('LIB01', NS);
    expect(page1.items).toHaveLength(1);
    expect(page1.next).toBe('cursor-p2');
    expect(fetchMock).toHaveBeenNthCalledWith(
      1,
      '/api/libraries/LIB01/admin/pools?limit=100',
      expect.objectContaining({
        method: 'GET',
        headers: expect.objectContaining({
          'x-tapers-catalog-namespace': NS,
        }),
      }),
    );
    const firstHeaders = (fetchMock.mock.calls[0] as unknown as [string, RequestInit])[1]
      .headers as Record<string, string>;
    expect(firstHeaders['x-tapers-logical-library']).toBeUndefined();

    await listPools('LIB01', NS, { logicalLibrary: LL, after: 'cursor-p2', limit: 50 });
    expect(fetchMock).toHaveBeenNthCalledWith(
      2,
      '/api/libraries/LIB01/admin/pools?limit=50&after=cursor-p2',
      expect.objectContaining({
        method: 'GET',
        headers: expect.objectContaining({
          'x-tapers-catalog-namespace': NS,
          'x-tapers-logical-library': LL,
        }),
      }),
    );
  });

  it('fetches a single pool by UUID or name with optional logical-library scope', async () => {
    const fetchMock = jest.fn(async () =>
      jsonResponse(200, {
        library_serial: 'LIB01',
        namespace: NS,
        logical_library: LL,
        pool: SAMPLE_POOL,
      }),
    );
    global.fetch = fetchMock as unknown as typeof fetch;

    const detail = await getPool('LIB01', NS, POOL_ID, LL);
    expect(detail.pool.id).toBe(POOL_ID);
    expect(fetchMock).toHaveBeenCalledWith(
      `/api/libraries/LIB01/admin/pools/${POOL_ID}`,
      expect.objectContaining({
        method: 'GET',
        headers: expect.objectContaining({
          'x-tapers-catalog-namespace': NS,
          'x-tapers-logical-library': LL,
        }),
      }),
    );
  });

  it('sends canonical JSON for previewCreatePool, createPool, and polls getPoolCreateStatus', async () => {
    const previewBody = {
      version: 1 as const,
      name: 'archive',
      file_limit: 1000000,
      tapes: ['T00001L8'],
    };
    const createBody = {
      version: 1 as const,
      id: POOL_ID,
      name: 'archive',
      file_limit: 1000000,
      created_at_millis: 1700000000000,
      policy: DEFAULT_POLICY,
      tapes: ['T00001L8'],
      confirm_format: true,
    };

    const fetchMock = jest
      .fn()
      .mockResolvedValueOnce(
        jsonResponse(200, {
          version: 1,
          library_serial: 'LIB01',
          namespace: NS,
          logical_library: LL,
          status: 'eligible',
          name: 'archive',
          name_available: true,
          file_limit: 1000000,
          tapes: [{ barcode: 'T00001L8', status: 'eligible' }],
        }),
      )
      .mockResolvedValueOnce(
        jsonResponse(202, {
          version: 1,
          library_serial: 'LIB01',
          namespace: NS,
          logical_library: LL,
          id: POOL_ID,
          name: 'archive',
          file_limit: 1000000,
          status: 'queued',
          confirm_format: true,
          tapes: [{ barcode: 'T00001L8', status: 'queued' }],
          detail: null,
          pool: null,
        }),
      )
      .mockResolvedValueOnce(
        jsonResponse(200, {
          version: 1,
          library_serial: 'LIB01',
          namespace: NS,
          logical_library: LL,
          id: POOL_ID,
          name: 'archive',
          file_limit: 1000000,
          status: 'succeeded',
          confirm_format: true,
          tapes: [{ barcode: 'T00001L8', status: 'succeeded' }],
          detail: null,
          pool: SAMPLE_POOL,
        }),
      );
    global.fetch = fetchMock as unknown as typeof fetch;

    const preview = await previewCreatePool('LIB01', NS, previewBody, LL);
    expect(preview.status).toBe('eligible');
    expect(fetchMock).toHaveBeenNthCalledWith(
      1,
      '/api/libraries/LIB01/admin/pool-create/preview',
      expect.objectContaining({
        method: 'POST',
        headers: expect.objectContaining({
          'x-tapers-catalog-namespace': NS,
          'x-tapers-logical-library': LL,
          'Content-Type': 'application/json',
        }),
        body: '{"file_limit":1000000,"name":"archive","tapes":["T00001L8"],"version":1}',
      }),
    );

    const created = await createPool('LIB01', NS, createBody, LL);
    expect(created.status).toBe(202);
    expect(isPoolCreateStatusResponse(created.data)).toBe(true);
    expect(isTerminalPoolCreateStatus('queued')).toBe(false);
    expect(isTerminalPoolCreateStatus('running')).toBe(false);
    expect(isTerminalPoolCreateStatus('succeeded')).toBe(true);
    expect(isTerminalPoolCreateStatus('blocked')).toBe(true);
    expect(fetchMock).toHaveBeenNthCalledWith(
      2,
      '/api/libraries/LIB01/admin/pools',
      expect.objectContaining({
        method: 'POST',
        body: `{"confirm_format":true,"created_at_millis":1700000000000,"file_limit":1000000,"id":"${POOL_ID}","name":"archive","policy":{"low_space_warning_enabled":true,"low_space_warning_threshold":0,"media_restriction":"none","mount_limit":0,"no_space_warning_enabled":true},"tapes":["T00001L8"],"version":1}`,
      }),
    );

    const status = await getPoolCreateStatus('LIB01', NS, POOL_ID, LL);
    expect(status.status).toBe('succeeded');
    expect(status.pool?.id).toBe(POOL_ID);
    expect(fetchMock).toHaveBeenNthCalledWith(
      3,
      `/api/libraries/LIB01/admin/pool-create/${POOL_ID}`,
      expect.objectContaining({
        method: 'GET',
        headers: expect.objectContaining({
          'x-tapers-catalog-namespace': NS,
          'x-tapers-logical-library': LL,
        }),
      }),
    );
  });

  it('builds and sends PATCH updatePool with matching logical_library presence in body and header', async () => {
    const taskRes = {
      version: 1,
      library_serial: 'LIB01',
      namespace: NS,
      operation: OP_ID,
      epoch: 3,
      request: {},
      fingerprint: 'a'.repeat(64),
      status: 'queued',
      created_at_millis: 1700000000000,
      completed_at_millis: null,
      owner_epoch: 0,
      result: null,
    };
    const fetchMock = jest.fn(async () => jsonResponse(202, taskRes));
    global.fetch = fetchMock as unknown as typeof fetch;

    const unscopedReq = buildUpdatePoolRequest({
      library: 'LIB01',
      namespace: NS,
      epoch: 3,
      operation: OP_ID,
      poolId: POOL_ID,
      revision: 2,
      patch: { file_limit: 2000000, media_restriction: 'LTO8' },
    });
    expect(unscopedReq.change.logical_library).toBeUndefined();
    expect('logical_library' in unscopedReq.change).toBe(false);

    await updatePool('LIB01', NS, POOL_ID, unscopedReq);
    expect(fetchMock).toHaveBeenNthCalledWith(
      1,
      `/api/libraries/LIB01/admin/pools/${POOL_ID}`,
      expect.objectContaining({
        method: 'PATCH',
        body: `{"change":{"id":"${POOL_ID}","kind":"pool","patch":{"file_limit":2000000,"media_restriction":"LTO8"},"revision":2},"epoch":3,"library":"LIB01","namespace":"${NS}","operation":"${OP_ID}","version":1}`,
      }),
    );

    const scopedReq = buildUpdatePoolRequest({
      library: 'LIB01',
      namespace: NS,
      epoch: 3,
      operation: OP_ID,
      poolId: POOL_ID,
      revision: 2,
      patch: { mount_limit: 4 },
      logicalLibrary: LL,
    });
    expect(scopedReq.change.logical_library).toBe(LL);

    await updatePool('LIB01', NS, POOL_ID, scopedReq, LL);
    expect(fetchMock).toHaveBeenNthCalledWith(
      2,
      `/api/libraries/LIB01/admin/pools/${POOL_ID}`,
      expect.objectContaining({
        method: 'PATCH',
        headers: expect.objectContaining({
          'x-tapers-catalog-namespace': NS,
          'x-tapers-logical-library': LL,
        }),
        body: `{"change":{"id":"${POOL_ID}","kind":"pool","logical_library":"${LL}","patch":{"mount_limit":4},"revision":2},"epoch":3,"library":"LIB01","namespace":"${NS}","operation":"${OP_ID}","version":1}`,
      }),
    );
  });

  it('builds and sends DELETE deletePool with kind pool-delete and matching logical_library', async () => {
    const taskRes = {
      version: 1,
      library_serial: 'LIB01',
      namespace: NS,
      operation: OP_ID,
      epoch: 3,
      request: {},
      fingerprint: 'b'.repeat(64),
      status: 'queued',
      created_at_millis: 1700000000000,
      completed_at_millis: null,
      owner_epoch: 0,
      result: null,
    };
    const fetchMock = jest.fn(async () => jsonResponse(202, taskRes));
    global.fetch = fetchMock as unknown as typeof fetch;

    const req = buildDeletePoolRequest({
      library: 'LIB01',
      namespace: NS,
      epoch: 3,
      operation: OP_ID,
      poolId: POOL_ID,
      revision: 2,
      logicalLibrary: LL,
    });

    await deletePool('LIB01', NS, POOL_ID, req, LL);
    expect(fetchMock).toHaveBeenCalledWith(
      `/api/libraries/LIB01/admin/pools/${POOL_ID}`,
      expect.objectContaining({
        method: 'DELETE',
        headers: expect.objectContaining({
          'x-tapers-catalog-namespace': NS,
          'x-tapers-logical-library': LL,
        }),
        body: `{"change":{"id":"${POOL_ID}","kind":"pool-delete","logical_library":"${LL}","revision":2},"epoch":3,"library":"LIB01","namespace":"${NS}","operation":"${OP_ID}","version":1}`,
      }),
    );
  });

  it('fetches lightweight logical-library options and pool tape summaries', async () => {
    const fetchMock = jest
      .fn()
      .mockResolvedValueOnce(
        jsonResponse(200, {
          version: 1,
          library_serial: 'LIB01',
          namespace: NS,
          items: [{ id: LL, name: 'll-prod', revision: 1 }],
        }),
      )
      .mockResolvedValueOnce(
        jsonResponse(200, {
          version: 1,
          library_serial: 'LIB01',
          namespace: NS,
          pool: POOL_ID,
          items: [
            {
              barcode: 'T00001L8',
              state: 'appendable',
              status: 'ok',
              online: true,
              usable: 12000000000000,
              used: 1000000000,
            },
          ],
          next: null,
        }),
      );
    global.fetch = fetchMock as unknown as typeof fetch;

    const llList = await listLogicalLibraryOptions('LIB01', NS);
    expect(llList).toEqual([{ id: LL, name: 'll-prod', revision: 1 }]);
    expect(fetchMock).toHaveBeenNthCalledWith(
      1,
      '/api/libraries/LIB01/admin/logical-libraries',
      expect.objectContaining({
        method: 'GET',
        headers: expect.objectContaining({ 'x-tapers-catalog-namespace': NS }),
      }),
    );

    const tapes = await listPoolTapesSummary('LIB01', NS, POOL_ID);
    expect(tapes.items).toHaveLength(1);
    expect(tapes.items[0].barcode).toBe('T00001L8');
    expect(fetchMock).toHaveBeenNthCalledWith(
      2,
      `/api/libraries/LIB01/admin/pools/${POOL_ID}/tapes?limit=100`,
      expect.objectContaining({
        method: 'GET',
        headers: expect.objectContaining({ 'x-tapers-catalog-namespace': NS }),
      }),
    );
  });

  it('computes pool capacity coverage excluding cleaning and unknown-capacity tapes (AC08)', () => {
    const stats = computePoolCapacityStats([
      { barcode: 'T1', usable: 10_000_000_000_000, used: 2_000_000_000_000, available: 8_000_000_000_000 },
      { barcode: 'T2', usable: 10_000_000_000_000, used: 3_000_000_000_000, available: 7_000_000_000_000 },
      { barcode: 'T3', usable: null, used: null, available: null },
      { barcode: 'CLN1', purpose: 'cleaning', usable: 1_000_000_000_000 },
    ]);

    expect(stats.memberCount).toBe(3);
    expect(stats.validCount).toBe(2);
    expect(stats.coverageLabel).toBe('2/3');
    expect(stats.totalUsable).toBe(20_000_000_000_000);
    expect(stats.totalUsed).toBe(5_000_000_000_000);
    expect(stats.totalAvailable).toBe(15_000_000_000_000);
  });

  it('computes human-readable diff items for pool edits and fetches replicated pool by ID (AC08)', async () => {
    const diffs = computePoolDiff(SAMPLE_POOL, {
      name: 'archive-v2',
      file_limit: 2000000,
      policy: { ...DEFAULT_POLICY, media_restriction: 'LTO8' },
    });
    expect(diffs.map((d) => d.field)).toEqual(['name', 'file_limit', 'media_restriction']);

    const fetchMock = jest.fn(async () =>
      jsonResponse(200, {
        replicated_pool: {
          id: 'rep-uuid-1',
          name: 'R',
          status: 'succeeded',
          members: [
            { pool_id: 'pa', pool_name: 'PA', library_serial: 'LIB-A', status: 'ok' },
            { pool_id: 'pb', pool_name: 'PB', library_serial: 'LIB-B', status: 'ok' },
          ],
          conflict_summary: null,
        },
      }),
    );
    global.fetch = fetchMock as unknown as typeof fetch;

    const rep = await getReplicatedPool('rep-uuid-1');
    expect(rep.id).toBe('rep-uuid-1');
    expect(rep.members).toHaveLength(2);
    expect(fetchMock).toHaveBeenCalledWith(
      '/api/admin/replicated-pools/rep-uuid-1',
      expect.objectContaining({ method: 'GET' }),
    );
  });

  it('lists pools across libraries and tracks partial failures', async () => {
    const fetchMock = jest
      .fn()
      .mockResolvedValueOnce(
        jsonResponse(200, {
          library_serial: 'LIB01',
          namespace: NS,
          items: [SAMPLE_POOL],
          next: null,
        }),
      )
      .mockResolvedValueOnce(jsonResponse(503, { error: 'unavailable' }));
    global.fetch = fetchMock as unknown as typeof fetch;

    const res = await listPoolsAcrossLibraries([
      { library_serial: 'LIB01', namespace: NS },
      { library_serial: 'LIB02', namespace: NS },
    ]);
    expect(res.loadedLibraries).toEqual(['LIB01']);
    expect(res.failedLibraries).toHaveLength(1);
    expect(res.items).toHaveLength(1);
  });
});
