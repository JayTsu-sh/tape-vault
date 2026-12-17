import { ApiError } from '../http';
import {
  buildRescanRequest,
  computeSharedIeSummary,
  extractRobotMedia,
  extractSharedIeSlots,
  extractStorageSlots,
  getLibraryDetail,
  getLibraryDisplayName,
  getLibraryHandoff,
  handoffPath,
  isHandoffInProgress,
  isSlotLayoutComplete,
  rescanLibrary,
  rescanLibraryPath,
  resolveInventoryState,
  submitLibraryHandoff,
} from '../librariesApi';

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
const OP_RESCAN = '22222222-2222-4222-8222-222222222222';
const OP_RELEASE = '33333333-3333-4333-8333-333333333333';
const OP_ACQUIRE = '44444444-4444-4444-8444-444444444444';

describe('librariesApi', () => {
  const originalFetch = global.fetch;

  afterEach(() => {
    global.fetch = originalFetch;
    jest.restoreAllMocks();
  });

  it('fetches physical library detail with x-tapers-catalog-namespace header', async () => {
    const fetchMock = jest.fn(async () =>
      jsonResponse(200, {
        version: 1,
        library_serial: 'LIB01',
        namespace: NS,
        library: {
          library_serial: 'LIB01',
          namespace: NS,
          owner_epoch: 5,
          num_of_drives: 2,
          num_of_slots: 40,
          num_of_ieslots: 3,
          num_of_volumes: 12,
          drive_serials: ['DRV1', 'DRV2'],
          inventory: {
            owner: 1,
            round: 3,
            observed_at: '2026-01-01T00:00:00Z',
          },
        },
      }),
    );
    global.fetch = fetchMock as unknown as typeof fetch;

    const detail = await getLibraryDetail('LIB01', NS);
    expect(detail.library_serial).toBe('LIB01');
    expect(detail.library.num_of_drives).toBe(2);
    expect(detail.library.inventory?.round).toBe(3);

    expect(fetchMock).toHaveBeenCalledWith(
      '/api/libraries/LIB01/admin/library',
      expect.objectContaining({
        method: 'GET',
        headers: expect.objectContaining({
          'x-tapers-catalog-namespace': NS,
        }),
      }),
    );
  });

  it('sends canonical ManagementRequest envelope for rescanLibrary', async () => {
    const expectedBody =
      `{"change":{"kind":"library-rescan"},"epoch":7,"library":"LIB01","namespace":"${NS}","operation":"${OP_RESCAN}","version":1}`;

    const fetchMock = jest.fn(async () =>
      jsonResponse(202, {
        version: 1,
        library_serial: 'LIB01',
        namespace: NS,
        operation: OP_RESCAN,
        epoch: 7,
        request: buildRescanRequest('LIB01', NS, 7, OP_RESCAN),
        fingerprint: 'a'.repeat(64),
        status: 'queued',
        created_at_millis: 1700000000000,
        completed_at_millis: null,
        owner_epoch: 0,
        result: null,
      }),
    );
    global.fetch = fetchMock as unknown as typeof fetch;

    const res = await rescanLibrary('LIB01', NS, 7, OP_RESCAN);
    expect(res.status).toBe(202);
    expect(res.data.status).toBe('queued');
    expect(rescanLibraryPath('LIB01')).toBe('/libraries/LIB01/admin/library/rescan');

    expect(fetchMock).toHaveBeenCalledWith(
      '/api/libraries/LIB01/admin/library/rescan',
      expect.objectContaining({
        method: 'POST',
        body: expectedBody,
        headers: expect.objectContaining({
          'x-tapers-catalog-namespace': NS,
          'Content-Type': 'application/json',
        }),
      }),
    );
  });

  it('submits library handoff release and acquire with canonical JSON and handles loading phase', async () => {
    const fetchMock = jest
      .fn()
      .mockResolvedValueOnce(
        jsonResponse(202, {
          library_serial: 'LIB01',
          namespace: NS,
          operation: OP_RELEASE,
          release: null,
          phase: 'releasing',
          owner_epoch: 5,
          devices: ['LIB01', 'DRV1'],
          detail: null,
        }),
      )
      .mockResolvedValueOnce(
        jsonResponse(202, {
          library_serial: 'LIB01',
          namespace: NS,
          operation: OP_ACQUIRE,
          release: OP_RELEASE,
          phase: 'loading',
          owner_epoch: 6,
          devices: ['LIB01', 'DRV1'],
          detail: '正在重新接管驱动器',
        }),
      );
    global.fetch = fetchMock as unknown as typeof fetch;

    const releaseRes = await submitLibraryHandoff('LIB01', NS, OP_RELEASE, { action: 'release' });
    expect(releaseRes.status).toBe(202);
    expect(releaseRes.data.phase).toBe('releasing');
    expect(isHandoffInProgress(releaseRes.data.phase)).toBe(true);
    expect(handoffPath('LIB01', OP_RELEASE)).toBe(
      `/libraries/LIB01/admin/library/handoffs/${OP_RELEASE}`,
    );

    expect(fetchMock).toHaveBeenNthCalledWith(
      1,
      `/api/libraries/LIB01/admin/library/handoffs/${OP_RELEASE}`,
      expect.objectContaining({
        method: 'PUT',
        body: '{"action":"release"}',
        headers: expect.objectContaining({
          'x-tapers-catalog-namespace': NS,
          'Content-Type': 'application/json',
        }),
      }),
    );

    const acquireRes = await submitLibraryHandoff('LIB01', NS, OP_ACQUIRE, {
      action: 'acquire',
      release: OP_RELEASE,
    });
    expect(acquireRes.status).toBe(202);
    expect(acquireRes.data.phase).toBe('loading');
    expect(isHandoffInProgress(acquireRes.data.phase)).toBe(true);

    expect(fetchMock).toHaveBeenNthCalledWith(
      2,
      `/api/libraries/LIB01/admin/library/handoffs/${OP_ACQUIRE}`,
      expect.objectContaining({
        method: 'PUT',
        body: `{"action":"acquire","release":"${OP_RELEASE}"}`,
        headers: expect.objectContaining({
          'x-tapers-catalog-namespace': NS,
          'Content-Type': 'application/json',
        }),
      }),
    );
  });

  it('queries handoff status by operation UUID and propagates verbatim backend errors', async () => {
    const fetchMock = jest
      .fn()
      .mockResolvedValueOnce(
        jsonResponse(200, {
          library_serial: 'LIB01',
          namespace: NS,
          operation: OP_RELEASE,
          release: null,
          phase: 'released',
          owner_epoch: 5,
          devices: ['LIB01', 'DRV1'],
          detail: null,
        }),
      )
      .mockResolvedValueOnce(
        jsonResponse(404, {
          error: '带库交还或加载请求不存在',
        }),
      )
      .mockResolvedValueOnce(
        jsonResponse(405, {
          error: '带库交还与加载需要逐驱动器 FDB writer',
        }),
      );
    global.fetch = fetchMock as unknown as typeof fetch;

    const handoff = await getLibraryHandoff('LIB01', NS, OP_RELEASE);
    expect(handoff.phase).toBe('released');
    expect(isHandoffInProgress(handoff.phase)).toBe(false);
    expect(fetchMock).toHaveBeenNthCalledWith(
      1,
      `/api/libraries/LIB01/admin/library/handoffs/${OP_RELEASE}`,
      expect.objectContaining({
        method: 'GET',
        headers: expect.objectContaining({
          'x-tapers-catalog-namespace': NS,
        }),
      }),
    );

    await expect(getLibraryHandoff('LIB01', NS, OP_ACQUIRE)).rejects.toMatchObject({
      status: 404,
      error: '带库交还或加载请求不存在',
    });

    try {
      await submitLibraryHandoff('LIB01', NS, OP_RELEASE, { action: 'release' });
      fail('expected 405 error');
    } catch (err) {
      expect(err).toBeInstanceOf(ApiError);
      expect((err as ApiError).status).toBe(405);
      expect((err as ApiError).error).toBe('带库交还与加载需要逐驱动器 FDB writer');
    }
  });

  it('resolves display name fallback, inventory_state (AC03), slot layout completeness (AC04), and deduplicated shared I/E (AC13)', () => {
    expect(getLibraryDisplayName({ library_serial: 'LIB01' })).toBe('LIB01');
    expect(getLibraryDisplayName({ library_serial: 'LIB01', name: '库 A' })).toBe('库 A');

    // AC03: uncollected vs current empty
    expect(resolveInventoryState({ inventory_state: 'uncollected' })).toBe('uncollected');
    expect(
      resolveInventoryState({
        inventory_state: 'current',
        inventory_collected_at: '2026-12-15T10:00:00Z',
        num_of_volumes: 0,
      }),
    ).toBe('current');

    // AC04: missing full layout never fabricates slots
    const partialSlots = extractStorageSlots({
      num_of_slots: 10,
      layout_complete: false,
      storage_slots: [{ address: 1001, status: 'data', barcode: 'AA001L8' }],
    });
    expect(partialSlots).toHaveLength(1);
    expect(isSlotLayoutComplete({ num_of_slots: 10, layout_complete: false }, partialSlots)).toBe(
      false,
    );

    const completeSlots = extractStorageSlots({
      num_of_slots: 2,
      layout_complete: true,
      storage_slots: [
        { address: 1001, status: 'empty' },
        { address: 1002, status: 'reserved', reserved: true },
      ],
    });
    expect(completeSlots).toHaveLength(2);
    expect(completeSlots?.[1].status).toBe('reserved');
    expect(isSlotLayoutComplete({ num_of_slots: 2, layout_complete: true }, completeSlots)).toBe(
      true,
    );

    // Robot media extraction
    const robot = extractRobotMedia({
      robot_media: [{ address: 1, barcode: 'AA009L8', status: 'data' }],
    });
    expect(robot).toEqual([{ address: 1, barcode: 'AA009L8', status: 'data' }]);

    // AC13: shared I/E deduplicated per physical library and uncollected returns collected=false
    expect(
      extractSharedIeSlots({
        inventory_state: 'uncollected',
        shared_ie_slots: [{ address: 16, status: 'empty' }],
      }),
    ).toBeNull();

    const deduped = computeSharedIeSummary([
      {
        library_serial: 'LIB-A',
        inventory_state: 'current',
        shared_ie_slots: [
          { address: 16, status: 'data', barcode: 'AA001L8' },
          { address: 17, status: 'empty' },
        ],
      },
      // Duplicate physical library entry must not double-count shared I/E
      {
        library_serial: 'LIB-A',
        inventory_state: 'current',
        shared_ie_slots: [
          { address: 16, status: 'data', barcode: 'AA001L8' },
          { address: 17, status: 'empty' },
        ],
      },
    ]);
    expect(deduped).toEqual({ collected: true, occupied: 1, total: 2 });

    expect(
      computeSharedIeSummary([{ library_serial: 'LIB-U', inventory_state: 'uncollected' }]),
    ).toEqual({ collected: false, occupied: null, total: null });
  });
});

describe('physical I/E inventory layout', () => {
  const inventory = {
    num_of_ieslots: 5,
    slot_layout: { ie_start: 101, storage_start: 1001 },
    volumes: [
      { element_type: 3, address: 101, medium_type: 2, barcode: 'CLN001' },
      { element_type: 3, address: 104, medium_type: 1, barcode: 'DATA01' },
      { element_type: 2, address: 1001, medium_type: 1, barcode: 'DATA02' },
    ],
  };
  it('uses the physical address map and counts occupied shared slots once', () => {
    const lib = { library_serial: 'A', inventory };
    const slots = extractSharedIeSlots(lib);
    expect(slots?.map(s => s.address)).toEqual([101, 102, 103, 104, 105]);
    expect(slots?.map(s => s.status)).toEqual(['cleaning', 'empty', 'empty', 'data', 'empty']);
    expect(slots?.[3]).toMatchObject({ barcode: 'DATA01', display_index: 4 });
    expect(computeSharedIeSummary([lib, lib])).toEqual({ collected: true, total: 5, occupied: 2 });
  });
  it('does not turn incomplete or contradictory inventory into empty slots', () => {
    expect(extractSharedIeSlots({ inventory: { ...inventory, volumes: undefined } })).toBeNull();
    expect(extractSharedIeSlots({ inventory: { ...inventory, slot_layout: null } })).toBeNull();
    expect(extractSharedIeSlots({ inventory: { ...inventory, volumes: [...inventory.volumes, inventory.volumes[0]] } })).toBeNull();
    expect(extractSharedIeSlots({ inventory: { ...inventory, slot_layout: { ie_start: 65535 } } })).toBeNull();
    expect(extractSharedIeSlots({ inventory: { ...inventory, volumes: [] } })?.every(s => s.status === 'empty')).toBe(true);
  });
});

it('区分未采集、完整空库存与已失效观测', () => {
  const observed_at = '2026-12-16T01:02:03Z';
  expect(resolveInventoryState({ inventory: null, num_of_drives: null, num_of_slots: null, num_of_volumes: null })).toBe('uncollected');
  expect(resolveInventoryState({ inventory: { observed_at }, num_of_volumes: 0 })).toBe('current');
  expect(resolveInventoryState({ inventory: { observed_at }, inventory_owner_current: false })).toBe('stale');
  expect(resolveInventoryState({ inventory_state: 'current', inventory_observation: { observed_at, owner_matches_current: false } })).toBe('stale');
});

it('显式运维槽位库存不完整或空槽带条码时不计为空闲', () => {
  const shared_ie_slots = [{ address: 2, display_index: 1, status: 'empty' as const, barcode: 'T00001L8' }];
  expect(extractSharedIeSlots({ layout_complete: false, num_of_ieslots: 1, shared_ie_slots })).toBeNull();
  expect(extractSharedIeSlots({ num_of_ieslots: 1, shared_ie_slots })?.[0].status).toBe('unknown');
});
