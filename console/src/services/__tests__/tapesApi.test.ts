import { serializeCanonicalJson } from '../canonicalJson';
import { ApiError } from '../http';
import {
  buildAssignTapeMutation,
  buildImportTapeMutation,
  buildMoveTapeMutation,
  buildOfflineTapeMutation,
  buildOnlineTapeMutation,
  buildReclaimTapeMutation,
  buildSetTapeMutation,
  buildUnassignTapeMutation,
  buildValidateTapeMutation,
  encodeBase64UrlNoPad,
  formatCapacityBytes,
  formatCapacityDisplay,
  getLibraryTape,
  getPoolTape,
  getTapePolicy,
  getTapeRowKey,
  isTapeInSharedIe,
  isTapeOwnedByOtherLogicalLibrary,
  listFilterLogicalLibraries,
  listFilterPools,
  listLibraryTapes,
  listPoolTapes,
  listTapesAcrossLibraries,
  resolveTapePresence,
  resolveTapePurpose,
} from '../tapesApi';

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

const SERIAL = 'LIB01';
const NS = '11111111-1111-4111-8111-111111111111';
const POOL_ID = '22222222-2222-4222-8222-222222222222';
const VOL_ID = '33333333-3333-4333-8333-333333333333';
const LL_ID = '44444444-4444-4444-8444-444444444444';
const OP_ID = '55555555-5555-4555-8555-555555555555';
const BARCODE = 'T00001L8';

describe('tapesApi', () => {
  const originalFetch = global.fetch;

  afterEach(() => {
    global.fetch = originalFetch;
    jest.restoreAllMocks();
  });

  describe('encodeBase64UrlNoPad & formatCapacityBytes', () => {
    it('encodes ASCII barcodes as URL-safe base64 without padding', () => {
      // 'T00001L8' -> base64 'VDAwMDAxTDg=' -> no pad 'VDAwMDAxTDg'
      expect(encodeBase64UrlNoPad('T00001L8')).toBe('VDAwMDAxTDg');
      // Verify URL-safe substitution (+ -> -, / -> _) and no '='
      expect(encodeBase64UrlNoPad('>>>???')).toBe('Pj4-Pz8_');
    });

    it('formats byte capacities in decimal (TB/GB) and binary (TiB/GiB) units', () => {
      expect(formatCapacityBytes(null, 'decimal')).toBe('-');
      expect(formatCapacityBytes(undefined, 'binary')).toBe('-');
      expect(formatCapacityBytes(0, 'decimal')).toBe('0 B');
      expect(formatCapacityBytes(0, 'binary')).toBe('0 B');

      // 12 * 10^12 bytes = 12.00 TB (decimal) vs ~10.91 TiB (binary)
      const twelveTb = 12_000_000_000_000;
      expect(formatCapacityBytes(twelveTb, 'decimal')).toBe('12.00 TB');
      expect(formatCapacityBytes(twelveTb, 'binary')).toBe('10.91 TiB');

      // 1 GiB = 1024^3 bytes
      const oneGiB = 1024 ** 3;
      expect(formatCapacityBytes(oneGiB, 'binary')).toBe('1.00 GiB');
      expect(formatCapacityBytes(oneGiB, 'decimal')).toBe('1.07 GB');
    });
  });

  describe('read endpoints', () => {
    it('lists library tapes with namespace and optional logicalLibrary header without leaking unit query param', async () => {
      const fetchMock = jest.fn().mockResolvedValue(
        jsonResponse(200, {
          version: 1,
          library_serial: SERIAL,
          namespace: NS,
          owner_epoch: 3,
          inventory_available: true,
          pool: null,
          items: [{ barcode: BARCODE, status: 'ok', state: 'appendable' }],
          next: null,
        }),
      );
      global.fetch = fetchMock as unknown as typeof fetch;

      const res = await listLibraryTapes(SERIAL, NS, {
        logicalLibrary: LL_ID,
        limit: 50,
      });

      expect(res.items).toHaveLength(1);
      expect(res.items[0].barcode).toBe(BARCODE);
      const [url, init] = fetchMock.mock.calls[0];
      expect(url).toBe('/api/libraries/LIB01/admin/tapes?limit=50');
      expect(url).not.toContain('unit=');
      expect(init.headers['x-tapers-catalog-namespace']).toBe(NS);
      expect(init.headers['x-tapers-logical-library']).toBe(LL_ID);
    });

    it('lists pool tapes via /pools/{pool}/tapes', async () => {
      const fetchMock = jest.fn().mockResolvedValue(
        jsonResponse(200, {
          version: 1,
          library_serial: SERIAL,
          namespace: NS,
          pool: POOL_ID,
          items: [{ barcode: BARCODE, pool_id: POOL_ID }],
          next: 'cursor-2',
        }),
      );
      global.fetch = fetchMock as unknown as typeof fetch;

      const res = await listPoolTapes(SERIAL, NS, POOL_ID, {
        logicalLibrary: LL_ID,
        after: 'cursor-1',
      });

      expect(res.next).toBe('cursor-2');
      const [url, init] = fetchMock.mock.calls[0];
      expect(url).toBe(`/api/libraries/LIB01/admin/pools/${POOL_ID}/tapes?after=cursor-1`);
      expect(init.headers['x-tapers-catalog-namespace']).toBe(NS);
      expect(init.headers['x-tapers-logical-library']).toBe(LL_ID);
    });

    it('fetches single library tape and single pool tape', async () => {
      const fetchMock = jest
        .fn()
        .mockResolvedValueOnce(
          jsonResponse(200, {
            version: 1,
            library_serial: SERIAL,
            namespace: NS,
            tape: { barcode: BARCODE, pool_id: null },
          }),
        )
        .mockResolvedValueOnce(
          jsonResponse(200, {
            version: 1,
            library_serial: SERIAL,
            namespace: NS,
            tape: { barcode: BARCODE, pool_id: POOL_ID },
          }),
        );
      global.fetch = fetchMock as unknown as typeof fetch;

      const unassigned = await getLibraryTape(SERIAL, NS, BARCODE, LL_ID);
      const pooled = await getPoolTape(SERIAL, NS, POOL_ID, BARCODE, LL_ID);

      expect(unassigned.tape.barcode).toBe(BARCODE);
      expect(pooled.tape.pool_id).toBe(POOL_ID);
      expect(fetchMock.mock.calls[0][0]).toBe(`/api/libraries/LIB01/admin/tapes/${BARCODE}`);
      expect(fetchMock.mock.calls[1][0]).toBe(
        `/api/libraries/LIB01/admin/pools/${POOL_ID}/tapes/${BARCODE}`,
      );
    });

    it('fetches tape policy using URL_SAFE_NO_PAD base64 target and without namespace header', async () => {
      const fetchMock = jest.fn().mockResolvedValue(
        jsonResponse(200, {
          library_serial: SERIAL,
          namespace: NS,
          kind: 'tape',
          target: BARCODE,
          policy: { revision: 2, online: true, blacklisted: false },
        }),
      );
      global.fetch = fetchMock as unknown as typeof fetch;

      const res = await getTapePolicy(SERIAL, BARCODE);
      expect(res.target).toBe(BARCODE);
      const [url, init] = fetchMock.mock.calls[0];
      expect(url).toBe('/api/libraries/LIB01/admin/policy?kind=tape&target=VDAwMDAxTDg');
      expect(init.headers['x-tapers-catalog-namespace']).toBeUndefined();
    });

    it('fetches filter pools and logical libraries dropdown lists', async () => {
      const fetchMock = jest
        .fn()
        .mockResolvedValueOnce(
          jsonResponse(200, {
            library_serial: SERIAL,
            namespace: NS,
            items: [{ id: POOL_ID, name: 'archive' }],
            next: null,
          }),
        )
        .mockResolvedValueOnce(
          jsonResponse(200, {
            version: 1,
            library_serial: SERIAL,
            namespace: NS,
            items: [{ id: LL_ID, name: 'll-prod', revision: 1 }],
          }),
        );
      global.fetch = fetchMock as unknown as typeof fetch;

      const pools = await listFilterPools(SERIAL, NS, LL_ID);
      const lls = await listFilterLogicalLibraries(SERIAL, NS);

      expect(pools.items[0].name).toBe('archive');
      expect(lls.items[0].name).toBe('ll-prod');
      expect(fetchMock.mock.calls[0][0]).toBe('/api/libraries/LIB01/admin/pools?limit=100');
      expect(fetchMock.mock.calls[0][1].headers['x-tapers-logical-library']).toBe(LL_ID);
      expect(fetchMock.mock.calls[1][0]).toBe('/api/libraries/LIB01/admin/logical-libraries');
    });

    it('passes through backend errors (405 / 409 / 404) as ApiError', async () => {
      const fetchMock = jest.fn().mockResolvedValue(
        jsonResponse(409, {
          error: 'namespace_changed',
          detail: '目录命名空间缺失、重复或已改变；请核对原请求',
        }),
      );
      global.fetch = fetchMock as unknown as typeof fetch;

      await expect(listLibraryTapes(SERIAL, NS)).rejects.toMatchObject({
        status: 409,
        error: 'namespace_changed',
        detail: '目录命名空间缺失、重复或已改变；请核对原请求',
      });
      await expect(listLibraryTapes(SERIAL, NS)).rejects.toBeInstanceOf(ApiError);
    });
  });

  describe('lifecycle mutation route hierarchy & canonical payloads', () => {
    it('routes unassigned move to /admin/tapes/{barcode}/move with explicit null pool/revision/volume', () => {
      const mutation = buildMoveTapeMutation({
        serial: SERIAL,
        namespace: NS,
        epoch: 4,
        operation: OP_ID,
        barcode: BARCODE,
        destination: 'ieslot',
        pool: null,
      });

      expect(mutation.method).toBe('POST');
      expect(mutation.path).toBe(`/libraries/${SERIAL}/admin/tapes/${BARCODE}/move`);
      expect(mutation.kind).toBe('media-move');
      expect(serializeCanonicalJson(mutation.body)).toBe(
        `{"change":{"barcode":"${BARCODE}","destination":"ieslot","kind":"media-move","pool":null,"revision":null,"volume":null},"epoch":4,"library":"${SERIAL}","namespace":"${NS}","operation":"${OP_ID}","version":1}`,
      );
    });

    it('routes pooled move to /admin/pools/{pool}/tapes/{barcode}/move with pool/revision/volume and logical_library', () => {
      const mutation = buildMoveTapeMutation({
        serial: SERIAL,
        namespace: NS,
        epoch: 4,
        operation: OP_ID,
        barcode: BARCODE,
        destination: 'homeslot',
        pool: POOL_ID,
        volume: VOL_ID,
        revision: 3,
        logicalLibrary: LL_ID,
      });

      expect(mutation.path).toBe(
        `/libraries/${SERIAL}/admin/pools/${POOL_ID}/tapes/${BARCODE}/move`,
      );
      expect(mutation.logicalLibrary).toBe(LL_ID);
      expect(serializeCanonicalJson(mutation.body)).toBe(
        `{"change":{"barcode":"${BARCODE}","destination":"homeslot","kind":"media-move","logical_library":"${LL_ID}","pool":"${POOL_ID}","revision":3,"volume":"${VOL_ID}"},"epoch":4,"library":"${SERIAL}","namespace":"${NS}","operation":"${OP_ID}","version":1}`,
      );
    });

    it('routes unassigned assign to /admin/tapes/{barcode}/assign and pooled assign to /admin/pools/{pool}/tapes/{barcode}/assign with confirm_format=true', () => {
      const unassignedAssign = buildAssignTapeMutation({
        serial: SERIAL,
        namespace: NS,
        epoch: 2,
        operation: OP_ID,
        barcode: BARCODE,
        targetPool: POOL_ID,
        volume: VOL_ID,
        forceFormat: false,
        currentPool: null,
      });

      expect(unassignedAssign.path).toBe(`/libraries/${SERIAL}/admin/tapes/${BARCODE}/assign`);
      expect(serializeCanonicalJson(unassignedAssign.body)).toBe(
        `{"change":{"barcode":"${BARCODE}","confirm_format":true,"force_format":false,"kind":"media-assign","pool":"${POOL_ID}","volume":"${VOL_ID}"},"epoch":2,"library":"${SERIAL}","namespace":"${NS}","operation":"${OP_ID}","version":1}`,
      );

      const pooledAssign = buildAssignTapeMutation({
        serial: SERIAL,
        namespace: NS,
        epoch: 2,
        operation: OP_ID,
        barcode: BARCODE,
        targetPool: POOL_ID,
        volume: VOL_ID,
        forceFormat: true,
        currentPool: POOL_ID,
      });

      expect(pooledAssign.path).toBe(
        `/libraries/${SERIAL}/admin/pools/${POOL_ID}/tapes/${BARCODE}/assign`,
      );
      expect(serializeCanonicalJson(pooledAssign.body)).toBe(
        `{"change":{"barcode":"${BARCODE}","confirm_format":true,"force_format":true,"kind":"media-assign","pool":"${POOL_ID}","volume":"${VOL_ID}"},"epoch":2,"library":"${SERIAL}","namespace":"${NS}","operation":"${OP_ID}","version":1}`,
      );
    });

    it('builds unassign, validate, and online mutations under pool hierarchy', () => {
      const unassign = buildUnassignTapeMutation({
        serial: SERIAL,
        namespace: NS,
        epoch: 5,
        operation: OP_ID,
        barcode: BARCODE,
        pool: POOL_ID,
        volume: VOL_ID,
        revision: 2,
      });
      expect(unassign.path).toBe(
        `/libraries/${SERIAL}/admin/pools/${POOL_ID}/tapes/${BARCODE}/unassign`,
      );
      expect(serializeCanonicalJson(unassign.body)).toBe(
        `{"change":{"barcode":"${BARCODE}","kind":"media-unassign","pool":"${POOL_ID}","revision":2,"volume":"${VOL_ID}"},"epoch":5,"library":"${SERIAL}","namespace":"${NS}","operation":"${OP_ID}","version":1}`,
      );

      const validate = buildValidateTapeMutation({
        serial: SERIAL,
        namespace: NS,
        epoch: 5,
        operation: OP_ID,
        barcode: BARCODE,
        pool: POOL_ID,
        volume: VOL_ID,
        revision: 2,
      });
      expect(validate.path).toBe(
        `/libraries/${SERIAL}/admin/pools/${POOL_ID}/tapes/${BARCODE}/validate`,
      );
      expect(serializeCanonicalJson(validate.body)).toBe(
        `{"change":{"barcode":"${BARCODE}","kind":"media-validate","pool":"${POOL_ID}","revision":2,"volume":"${VOL_ID}"},"epoch":5,"library":"${SERIAL}","namespace":"${NS}","operation":"${OP_ID}","version":1}`,
      );

      const online = buildOnlineTapeMutation({
        serial: SERIAL,
        namespace: NS,
        epoch: 5,
        operation: OP_ID,
        barcode: BARCODE,
        pool: POOL_ID,
        volume: VOL_ID,
        revision: 2,
      });
      expect(online.path).toBe(
        `/libraries/${SERIAL}/admin/pools/${POOL_ID}/tapes/${BARCODE}/online`,
      );
      expect(serializeCanonicalJson(online.body)).toBe(
        `{"change":{"barcode":"${BARCODE}","kind":"media-online","pool":"${POOL_ID}","revision":2,"volume":"${VOL_ID}"},"epoch":5,"library":"${SERIAL}","namespace":"${NS}","operation":"${OP_ID}","version":1}`,
      );
    });

    it('builds offline mutation with fixed patch.online=false and optional offline_message', () => {
      const offline = buildOfflineTapeMutation({
        serial: SERIAL,
        namespace: NS,
        epoch: 5,
        operation: OP_ID,
        barcode: BARCODE,
        pool: POOL_ID,
        volume: VOL_ID,
        revision: 4,
        offlineMessage: 'maint_window',
      });

      expect(offline.path).toBe(
        `/libraries/${SERIAL}/admin/pools/${POOL_ID}/tapes/${BARCODE}/offline`,
      );
      expect(serializeCanonicalJson(offline.body)).toBe(
        `{"change":{"barcode":"${BARCODE}","kind":"tape","patch":{"offline_message":"maint_window","online":false},"pool":"${POOL_ID}","revision":4,"volume":"${VOL_ID}"},"epoch":5,"library":"${SERIAL}","namespace":"${NS}","operation":"${OP_ID}","version":1}`,
      );
    });

    it('builds set mutation with blacklisted/offline patch and never emits online:true', () => {
      const setMutation = buildSetTapeMutation({
        serial: SERIAL,
        namespace: NS,
        epoch: 5,
        operation: OP_ID,
        barcode: BARCODE,
        pool: POOL_ID,
        volume: VOL_ID,
        revision: 4,
        patch: {
          blacklisted: true,
          online: false,
          offline_message: 'bad_media',
        },
      });

      expect(setMutation.path).toBe(
        `/libraries/${SERIAL}/admin/pools/${POOL_ID}/tapes/${BARCODE}/set`,
      );
      expect(serializeCanonicalJson(setMutation.body)).toBe(
        `{"change":{"barcode":"${BARCODE}","kind":"tape","patch":{"blacklisted":true,"offline_message":"bad_media","online":false},"pool":"${POOL_ID}","revision":4,"volume":"${VOL_ID}"},"epoch":5,"library":"${SERIAL}","namespace":"${NS}","operation":"${OP_ID}","version":1}`,
      );
    });

    it('builds import and reclaim mutations under pool hierarchy', () => {
      const importMutation = buildImportTapeMutation({
        serial: SERIAL,
        namespace: NS,
        epoch: 6,
        operation: OP_ID,
        barcode: BARCODE,
        pool: POOL_ID,
        volume: null,
        path: '/archive',
        mergeTapes: true,
      });
      expect(importMutation.path).toBe(
        `/libraries/${SERIAL}/admin/pools/${POOL_ID}/tapes/${BARCODE}/import`,
      );
      expect(serializeCanonicalJson(importMutation.body)).toBe(
        `{"change":{"barcode":"${BARCODE}","kind":"media-import","merge_tapes":true,"path":"/archive","pool":"${POOL_ID}","volume":null},"epoch":6,"library":"${SERIAL}","namespace":"${NS}","operation":"${OP_ID}","version":1}`,
      );

      const reclaimMutation = buildReclaimTapeMutation({
        serial: SERIAL,
        namespace: NS,
        epoch: 6,
        operation: OP_ID,
        barcode: BARCODE,
        pool: POOL_ID,
        volume: VOL_ID,
        revision: 7,
        unassign: true,
      });
      expect(reclaimMutation.path).toBe(
        `/libraries/${SERIAL}/admin/pools/${POOL_ID}/tapes/${BARCODE}/reclaim`,
      );
      expect(serializeCanonicalJson(reclaimMutation.body)).toBe(
        `{"change":{"barcode":"${BARCODE}","confirm_format":true,"kind":"media-reclaim","pool":"${POOL_ID}","revision":7,"unassign":true,"volume":"${VOL_ID}"},"epoch":6,"library":"${SERIAL}","namespace":"${NS}","operation":"${OP_ID}","version":1}`,
      );
    });
  });

  describe('P05 domain helpers & cross-library loading (AC02, AC07, AC12, AC15)', () => {
    it('keys same barcode across libraries independently via library_serial:barcode (AC02)', () => {
      expect(getTapeRowKey({ barcode: 'AA001L8', library_serial: 'LIB-A' })).toBe('LIB-A:AA001L8');
      expect(getTapeRowKey({ barcode: 'AA001L8', library_serial: 'LIB-B' })).toBe('LIB-B:AA001L8');
      expect(formatCapacityDisplay(null, 'decimal')).toBe('—');
      expect(formatCapacityDisplay(10_000_000_000_000, 'decimal')).toBe('10.00 TB');
    });

    it('resolves cleaning purpose, presence states, and cross-logical-library Shared I/E ownership (AC07, AC15)', () => {
      expect(resolveTapePurpose({ barcode: 'CLN001L8', purpose: 'cleaning' })).toBe('cleaning');
      expect(resolveTapePurpose({ barcode: 'CLN002L8', cleaning: true })).toBe('cleaning');
      expect(resolveTapePurpose({ barcode: 'T00001L8' })).toBe('data');

      expect(resolveTapePresence({ barcode: 'T1', presence: 'observed' })).toBe('observed');
      expect(resolveTapePresence({ barcode: 'T2', presence: 'not_observed' })).toBe('not_observed');
      expect(resolveTapePresence({ barcode: 'T3', presence: undefined })).toBe('unknown');

      const sharedIeTape = {
        barcode: 'AA001L8',
        library_serial: 'LIB-A',
        location_kind: 'ieslot',
        address: 1,
        pool_id: 'pool-pa',
        logical_library_id: 'll-a1',
        logical_library_name: 'A1',
      };
      expect(isTapeInSharedIe(sharedIeTape)).toBe(true);
      expect(isTapeOwnedByOtherLogicalLibrary(sharedIeTape, 'll-a2')).toBe(true);
      expect(isTapeOwnedByOtherLogicalLibrary(sharedIeTape, 'll-a1')).toBe(false);
    });

    it('继续读取有下一页的库，保留各库自己的游标', async () => {
      const fetchMock = jest.fn(async (url: string) => {
        const path = new URL(url, 'http://localhost');
        const serial = path.pathname.split('/')[3];
        const hasCursor = path.searchParams.get('after') === 'A-next';
        return jsonResponse(200, {
          library_serial: serial, namespace: NS,
          items: [{ barcode: hasCursor ? 'T101L8' : 'T001L8' }],
          next: serial === 'LIB-A' && !hasCursor ? 'A-next' : null,
        });
      });
      global.fetch = fetchMock as unknown as typeof fetch;
      const targets = ['LIB-A', 'LIB-B'].map((library_serial) => ({ library_serial, namespace: NS }));
      const first = await listTapesAcrossLibraries(targets);
      expect(first.items).toHaveLength(2);
      const second = await listTapesAcrossLibraries(targets, { after: first.nextByLibrary });
      expect(second.items.map((item) => item.barcode)).toEqual(['T101L8']);
      expect(second.hasMore).toBe(false);
      expect(fetchMock.mock.calls).toHaveLength(3);
    });

    it('逐行核对磁带身份，拒绝与跨库响应外层范围矛盾的页面', async () => {
      global.fetch = jest.fn(async () => jsonResponse(200, {
        library_serial: 'LIB-A', namespace: NS, next: 'next',
        items: [{ barcode: 'T1', library_serial: 'LIB-B', namespace: 'other' }],
      })) as unknown as typeof fetch;
      const result = await listTapesAcrossLibraries([{ library_serial: 'LIB-A', namespace: NS }]);
      expect(result.items).toEqual([]);
      expect(result.nextByLibrary).toEqual({});
      expect(result.failedLibraries.map((entry) => entry.library_serial)).toEqual(['LIB-A']);
    });

    it.each([undefined, LL_ID])('池列表在范围 %s 继续读取第二页', async (scope) => {
      const request = jest.fn()
        .mockResolvedValueOnce(jsonResponse(200, { library_serial: SERIAL, namespace: NS,
          items: [{ id: 'first', name: 'first' }], next: 'next' }))
        .mockResolvedValueOnce(jsonResponse(200, { library_serial: SERIAL, namespace: NS,
          items: [{ id: 'last', name: 'last' }], next: null }));
      global.fetch = request as unknown as typeof fetch;
      const result = await listFilterPools(SERIAL, NS, scope);
      expect(result.items.map((pool) => pool.id)).toEqual(['first', 'last']);
      expect(request.mock.calls[1][0]).toContain('after=next');
    });

    it('aggregates tapes across libraries and reports partial failure without dropping loaded libraries (AC12)', async () => {
      const fetchMock = jest
        .fn()
        .mockResolvedValueOnce(
          jsonResponse(200, {
            library_serial: 'LIB-A',
            namespace: NS,
            items: [{ barcode: 'SAME01L8', status: 'ok' }],
            next: null,
          }),
        )
        .mockResolvedValueOnce(jsonResponse(503, { error: 'unavailable' }));
      global.fetch = fetchMock as unknown as typeof fetch;

      const res = await listTapesAcrossLibraries([
        { library_serial: 'LIB-A', namespace: NS },
        { library_serial: 'LIB-B', namespace: NS },
      ]);

      expect(res.loadedLibraries).toEqual(['LIB-A']);
      expect(res.failedLibraries).toHaveLength(1);
      expect(res.failedLibraries[0].library_serial).toBe('LIB-B');
      expect(res.items).toHaveLength(1);
      expect(res.items[0].library_serial).toBe('LIB-A');
    });
  });
});
