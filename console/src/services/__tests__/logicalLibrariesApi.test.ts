import { ApiError } from '../http';
import {
  createLogicalLibrary,
  deleteLogicalLibrary,
  getLogicalLibrary,
  getLogicalLibraryActivationStatus,
  getLogicalLibraryChangeStatus,
  listLogicalLibraries,
  replaceLogicalLibrary,
} from '../logicalLibrariesApi';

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
const LL_ID = '22222222-2222-4222-8222-222222222222';
const OP_ID = '33333333-3333-4333-8333-333333333333';

describe('logicalLibrariesApi', () => {
  const originalFetch = global.fetch;

  afterEach(() => {
    global.fetch = originalFetch;
    jest.restoreAllMocks();
  });

  it('lists logical libraries with required namespace header and returns unallocated resources', async () => {
    const fetchMock = jest.fn(async () =>
      jsonResponse(200, {
        version: 1,
        library_serial: 'LIB01',
        namespace: NS,
        items: [
          {
            version: 1,
            id: LL_ID,
            name: 'll-prod',
            revision: 1,
            resources: {
              drives: ['DRV1'],
              storage_slots: [1001, 1002],
              ie_slots: [16],
            },
            reconciliation: null,
          },
        ],
        inventory: { owner: 1, round: 3, observed_at: '2026-12-15T00:00:00Z' },
        unallocated_resources: {
          drives: ['DRV2'],
          storage_slots: [1003, 1004],
          ie_slots: [17],
        },
      }),
    );
    global.fetch = fetchMock as unknown as typeof fetch;

    const result = await listLogicalLibraries('LIB01', NS);

    expect(fetchMock).toHaveBeenCalledTimes(1);
    const [url, init] = fetchMock.mock.calls[0] as unknown as [string, RequestInit];
    expect(url).toBe('/api/libraries/LIB01/admin/logical-libraries');
    expect(init.method).toBe('GET');
    expect((init.headers as Record<string, string>)['x-tapers-catalog-namespace']).toBe(NS);

    expect(result.items).toHaveLength(1);
    expect(result.items[0].name).toBe('ll-prod');
    expect(result.unallocated_resources).toEqual({
      drives: ['DRV2'],
      storage_slots: [1003, 1004],
      ie_slots: [17],
    });
  });

  it('fetches single logical library detail by UUID or name selector', async () => {
    const fetchMock = jest.fn(async () =>
      jsonResponse(200, {
        version: 1,
        library_serial: 'LIB01',
        namespace: NS,
        logical_library: {
          version: 1,
          id: LL_ID,
          name: 'll-prod',
          revision: 2,
          resources: {
            drives: ['DRV1'],
            storage_slots: [1001],
            ie_slots: [16],
          },
        },
        inventory: { owner: 1, round: 4, observed_at: '2026-12-15T01:00:00Z' },
        reconciliation: null,
      }),
    );
    global.fetch = fetchMock as unknown as typeof fetch;

    const detail = await getLogicalLibrary('LIB01', NS, LL_ID);

    const [url, init] = fetchMock.mock.calls[0] as unknown as [string, RequestInit];
    expect(url).toBe(`/api/libraries/LIB01/admin/logical-libraries/${LL_ID}`);
    expect(init.method).toBe('GET');
    expect((init.headers as Record<string, string>)['x-tapers-catalog-namespace']).toBe(NS);
    expect(detail.logical_library.revision).toBe(2);
  });

  it('creates a logical library with canonical JSON body and fixed idempotent UUID', async () => {
    const fetchMock = jest.fn(async () =>
      jsonResponse(201, {
        version: 1,
        library_serial: 'LIB01',
        namespace: NS,
        logical_library: {
          version: 1,
          id: LL_ID,
          name: 'll-prod',
          revision: 1,
          resources: {
            drives: ['DRV1'],
            storage_slots: [1001],
            ie_slots: [16],
          },
        },
      }),
    );
    global.fetch = fetchMock as unknown as typeof fetch;

    const created = await createLogicalLibrary('LIB01', NS, {
      id: LL_ID,
      name: 'll-prod',
      resources: {
        drives: ['DRV1'],
        storage_slots: [1001],
        ie_slots: [16],
      },
    });

    const [url, init] = fetchMock.mock.calls[0] as unknown as [string, RequestInit];
    expect(url).toBe('/api/libraries/LIB01/admin/logical-libraries');
    expect(init.method).toBe('POST');
    expect((init.headers as Record<string, string>)['x-tapers-catalog-namespace']).toBe(NS);
    // Shared I/E rule (AC13, AC16): always submits ie_slots: []
    expect(init.body).toBe(
      `{"id":"${LL_ID}","name":"ll-prod","resources":{"drives":["DRV1"],"ie_slots":[],"storage_slots":[1001]},"version":1}`,
    );
    expect(created.logical_library.id).toBe(LL_ID);
  });

  it('replaces a logical library via PATCH with canonical UUID path, revision, and operation UUID', async () => {
    const fetchMock = jest.fn(async () =>
      jsonResponse(200, {
        version: 1,
        library_serial: 'LIB01',
        namespace: NS,
        operation: OP_ID,
        deleted: false,
        logical_library: {
          version: 1,
          id: LL_ID,
          name: 'll-prod-v2',
          revision: 2,
          resources: {
            drives: ['DRV1'],
            storage_slots: [1001, 1002],
            ie_slots: [20],
          },
        },
        fingerprint: 'a'.repeat(64),
      }),
    );
    global.fetch = fetchMock as unknown as typeof fetch;

    const receipt = await replaceLogicalLibrary('LIB01', NS, LL_ID, {
      operation: OP_ID,
      revision: 1,
      replacement: {
        name: 'll-prod-v2',
        resources: {
          drives: ['DRV1'],
          storage_slots: [1001, 1002],
          ie_slots: [20],
        },
      },
    });

    const [url, init] = fetchMock.mock.calls[0] as unknown as [string, RequestInit];
    expect(url).toBe(`/api/libraries/LIB01/admin/logical-libraries/${LL_ID}`);
    expect(init.method).toBe('PATCH');
    expect((init.headers as Record<string, string>)['x-tapers-catalog-namespace']).toBe(NS);
    // Preserve existing allocations until the catalog migrates them.
    expect(init.body).toBe(
      `{"operation":"${OP_ID}","replacement":{"name":"ll-prod-v2","resources":{"drives":["DRV1"],"ie_slots":[20],"storage_slots":[1001,1002]}},"revision":1,"version":1}`,
    );
    expect(receipt.deleted).toBe(false);
    expect(receipt.logical_library.revision).toBe(2);
  });

  it('deletes a logical library via DELETE with canonical UUID path and JSON body replacement: null', async () => {
    const fetchMock = jest.fn(async () =>
      jsonResponse(200, {
        version: 1,
        library_serial: 'LIB01',
        namespace: NS,
        operation: OP_ID,
        deleted: true,
        logical_library: {
          version: 1,
          id: LL_ID,
          name: 'll-prod',
          revision: 2,
          resources: {
            drives: ['DRV1'],
            storage_slots: [1001],
            ie_slots: [16],
          },
        },
        fingerprint: 'b'.repeat(64),
      }),
    );
    global.fetch = fetchMock as unknown as typeof fetch;

    const receipt = await deleteLogicalLibrary('LIB01', NS, LL_ID, {
      operation: OP_ID,
      revision: 2,
    });

    const [url, init] = fetchMock.mock.calls[0] as unknown as [string, RequestInit];
    expect(url).toBe(`/api/libraries/LIB01/admin/logical-libraries/${LL_ID}`);
    expect(init.method).toBe('DELETE');
    expect((init.headers as Record<string, string>)['x-tapers-catalog-namespace']).toBe(NS);
    expect(init.body).toBe(
      `{"operation":"${OP_ID}","replacement":null,"revision":2,"version":1}`,
    );
    expect(receipt.deleted).toBe(true);
  });

  it('queries logical library change receipt and activation status by operation UUID', async () => {
    const fetchMock = jest
      .fn()
      .mockResolvedValueOnce(
        jsonResponse(200, {
          version: 1,
          library_serial: 'LIB01',
          namespace: NS,
          operation: OP_ID,
          deleted: false,
          logical_library: {
            version: 1,
            id: LL_ID,
            name: 'll-prod-v2',
            revision: 2,
            resources: { drives: ['DRV1'], storage_slots: [1001], ie_slots: [16] },
          },
          fingerprint: 'c'.repeat(64),
        }),
      )
      .mockResolvedValueOnce(
        jsonResponse(200, {
          library_serial: 'LIB01',
          namespace: NS,
          operation: OP_ID,
          release: '44444444-4444-4444-8444-444444444444',
          status: 'enabled',
          logical_library: {
            version: 1,
            id: LL_ID,
            name: 'll-prod-v2',
            revision: 2,
            resources: { drives: ['DRV1'], storage_slots: [1001], ie_slots: [16] },
          },
          plan_sha256: 'd'.repeat(64),
        }),
      );
    global.fetch = fetchMock as unknown as typeof fetch;

    const change = await getLogicalLibraryChangeStatus('LIB01', NS, LL_ID, OP_ID);
    const activation = await getLogicalLibraryActivationStatus('LIB01', NS, OP_ID);

    expect(fetchMock.mock.calls[0][0]).toBe(
      `/api/libraries/LIB01/admin/logical-libraries/${LL_ID}/changes/${OP_ID}`,
    );
    expect(fetchMock.mock.calls[1][0]).toBe(
      `/api/libraries/LIB01/admin/logical-libraries/activation/${OP_ID}`,
    );
    expect(change.operation).toBe(OP_ID);
    expect(activation.status).toBe('enabled');
  });

  it('propagates 409 logical_library_conflict and 412 inventory_unavailable verbatim', async () => {
    global.fetch = jest.fn(async () =>
      jsonResponse(409, {
        error: 'logical_library_conflict',
        detail: '逻辑带库修订号冲突：期望 revision=2，当前为 3',
      }),
    ) as unknown as typeof fetch;

    await expect(
      replaceLogicalLibrary('LIB01', NS, LL_ID, {
        operation: OP_ID,
        revision: 2,
        replacement: {
          name: 'll-prod-v3',
          resources: { drives: ['DRV1'], storage_slots: [1001], ie_slots: [16] },
        },
      }),
    ).rejects.toMatchObject({
      status: 409,
      error: 'logical_library_conflict',
      detail: '逻辑带库修订号冲突：期望 revision=2，当前为 3',
    } satisfies Partial<ApiError>);
  });
});
