import { serializeCanonicalJson } from '../canonicalJson';
import {
  DEFAULT_DRIVE_POLICY,
  buildDrivePolicyRequest,
  encodeBase64UrlNoPad,
  getDrive,
  getDrivePolicy,
  getNode,
  listDrives,
  listLogicalLibraryOptions,
  listNodes,
  normalizeDriveItem,
  normalizeDriveRole,
} from '../drivesApi';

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

describe('drivesApi', () => {
  const originalFetch = global.fetch;

  afterEach(() => {
    global.fetch = originalFetch;
    jest.restoreAllMocks();
  });

  it('encodes drive serials using URL_SAFE_NO_PAD Base64 without padding', () => {
    // "DRV1" -> RFJW1? Actually "DRV1" base64 is "RFJWMQ==" -> URL_SAFE_NO_PAD is "RFJWMQ"
    expect(encodeBase64UrlNoPad('DRV1')).toBe('RFJWMQ');
    // Input that produces '+' and '/' in standard base64: "??>" -> "Pz8+" -> "Pz8-"
    expect(encodeBase64UrlNoPad('??>')).toBe('Pz8-');
    expect(encodeBase64UrlNoPad('??/')).toBe('Pz8v');
    expect(encodeBase64UrlNoPad('DRV+01/A')).not.toMatch(/[+/=]/);
  });

  it('lists drives and gets single drive with namespace and optional logical library header', async () => {
    const fetchMock = jest.fn(async (url: string, _init?: RequestInit) => {
      if (url.endsWith('/admin/drives')) {
        return jsonResponse(200, {
          version: 1,
          library_serial: 'LIB01',
          namespace: NS,
          items: [
            {
              serial: 'DRV1',
              owner: 1,
              owner_epoch: 5,
              state: 'ready',
              volume: '44444444-4444-4444-8444-444444444444',
              recall: null,
            },
          ],
        });
      }
      return jsonResponse(200, {
        version: 1,
        library_serial: 'LIB01',
        namespace: NS,
        item: {
          serial: 'DRV1',
          owner: 1,
          owner_epoch: 5,
          state: 'ready',
          volume: '44444444-4444-4444-8444-444444444444',
          recall: null,
        },
      });
    });
    global.fetch = fetchMock as unknown as typeof fetch;

    const list = await listDrives('LIB01', NS, LL);
    expect(list.items).toHaveLength(1);
    expect(list.items[0].serial).toBe('DRV1');
    expect(fetchMock).toHaveBeenNthCalledWith(
      1,
      '/api/libraries/LIB01/admin/drives',
      expect.objectContaining({
        method: 'GET',
        headers: expect.objectContaining({
          'x-tapers-catalog-namespace': NS,
          'x-tapers-logical-library': LL,
        }),
      }),
    );

    const detail = await getDrive('LIB01', NS, 'DRV1');
    expect(detail.item.serial).toBe('DRV1');
    const secondHeaders = (fetchMock.mock.calls[1][1] as RequestInit).headers as Record<
      string,
      string
    >;
    expect(fetchMock.mock.calls[1][0]).toBe('/api/libraries/LIB01/admin/drives/DRV1');
    expect(secondHeaders['x-tapers-catalog-namespace']).toBe(NS);
    expect(secondHeaders['x-tapers-logical-library']).toBeUndefined();
  });

  it('fetches drive policy using URL_SAFE_NO_PAD base64 target without namespace header and fills defaults when absent', async () => {
    const fetchMock = jest
      .fn()
      .mockResolvedValueOnce(
        jsonResponse(200, {
          library_serial: 'LIB01',
          namespace: NS,
          kind: 'drive',
          target: 'DRV1',
          policy: { revision: 2, enabled: false, role: 'rg' },
        }),
      )
      .mockResolvedValueOnce(
        jsonResponse(200, {
          library_serial: 'LIB01',
          namespace: NS,
          kind: 'drive',
          target: 'DRV2',
        }),
      );
    global.fetch = fetchMock as unknown as typeof fetch;

    const policyRes = await getDrivePolicy('LIB01', 'DRV1');
    expect(policyRes.policy).toEqual({ revision: 2, enabled: false, role: 'rg' });
    expect(fetchMock).toHaveBeenNthCalledWith(
      1,
      '/api/libraries/LIB01/admin/policy?kind=drive&target=RFJWMQ',
      expect.objectContaining({ method: 'GET' }),
    );
    const headers = (fetchMock.mock.calls[0][1] as RequestInit).headers as Record<string, string>;
    expect(headers['x-tapers-catalog-namespace']).toBeUndefined();

    const defaultRes = await getDrivePolicy('LIB01', 'DRV2');
    expect(defaultRes.policy).toEqual(DEFAULT_DRIVE_POLICY);
  });

  it('lists cluster nodes, gets a single node, and lists logical library options', async () => {
    const fetchMock = jest.fn(async (url: string) => {
      if (url.endsWith('/admin/nodes')) {
        return jsonResponse(200, {
          version: 1,
          library_serial: 'LIB01',
          namespace: NS,
          active_node: 1,
          inventory_observation: {
            observed_at: '2026-01-01T00:00:00Z',
            owner: 1,
            round: 3,
            owner_current: true,
          },
          items: [
            {
              id: 1,
              endpoint: '10.0.0.1:8080',
              reported_eligible: true,
              reported_drives: 2,
              active: true,
            },
          ],
        });
      }
      if (url.endsWith('/admin/nodes/1')) {
        return jsonResponse(200, {
          version: 1,
          library_serial: 'LIB01',
          namespace: NS,
          active_node: 1,
          item: {
            id: 1,
            endpoint: '10.0.0.1:8080',
            reported_eligible: true,
            reported_drives: 2,
            active: true,
          },
        });
      }
      return jsonResponse(200, {
        version: 1,
        library_serial: 'LIB01',
        namespace: NS,
        items: [
          {
            version: 1,
            id: LL,
            name: 'll-prod',
            revision: 1,
            resources: { drives: ['DRV1'], storage_slots: [1001], ie_slots: [16] },
          },
        ],
      });
    });
    global.fetch = fetchMock as unknown as typeof fetch;

    const nodes = await listNodes('LIB01', NS);
    expect(nodes.items).toHaveLength(1);
    expect(nodes.active_node).toBe(1);
    expect(fetchMock).toHaveBeenNthCalledWith(
      1,
      '/api/libraries/LIB01/admin/nodes',
      expect.objectContaining({
        method: 'GET',
        headers: expect.objectContaining({ 'x-tapers-catalog-namespace': NS }),
      }),
    );

    const node = await getNode('LIB01', NS, 1);
    expect(node.item.endpoint).toBe('10.0.0.1:8080');
    expect(fetchMock).toHaveBeenNthCalledWith(
      2,
      '/api/libraries/LIB01/admin/nodes/1',
      expect.objectContaining({
        method: 'GET',
        headers: expect.objectContaining({ 'x-tapers-catalog-namespace': NS }),
      }),
    );

    const llOptions = await listLogicalLibraryOptions('LIB01', NS);
    expect(llOptions).toEqual([{ id: LL, name: 'll-prod', revision: 1, drives: ['DRV1'] }]);
    expect(fetchMock).toHaveBeenNthCalledWith(
      3,
      '/api/libraries/LIB01/admin/logical-libraries',
      expect.objectContaining({
        method: 'GET',
        headers: expect.objectContaining({ 'x-tapers-catalog-namespace': NS }),
      }),
    );
  });

  it('builds a canonical drive policy ManagementRequest and validates non-empty unique m/r/g role', () => {
    expect(normalizeDriveRole(['g', 'm', 'm'])).toBe('mg');

    const req = buildDrivePolicyRequest({
      library: 'LIB01',
      namespace: NS,
      epoch: 4,
      operation: OP,
      serial: 'DRV1',
      revision: 0,
      enabled: true,
      role: 'mr',
    });

    expect(serializeCanonicalJson(req)).toBe(
      `{"change":{"kind":"drive","patch":{"enabled":true,"role":"mr"},"revision":0,"serial":"DRV1"},"epoch":4,"library":"LIB01","namespace":"${NS}","operation":"${OP}","version":1}`,
    );

    expect(() =>
      buildDrivePolicyRequest({
        library: 'LIB01',
        namespace: NS,
        epoch: 4,
        operation: OP,
        serial: 'DRV1',
        revision: 0,
        enabled: true,
        role: '',
      }),
    ).toThrow();
  });

  it('normalizes inventory-only, runtime-only, and handoff drive responses while stripping topology fields (AC06)', () => {
    // 1. Inventory-only response: has address & barcode, no service_state -> service_state = unknown
    const invOnly = normalizeDriveItem(
      {
        serial: 'DRV-INV',
        address: 256,
        barcode: 'AA001L8',
        owner: 1,
        owner_epoch: 9,
      },
      'LIB-A',
      '2026-12-15T01:00:00Z',
    );
    expect(invOnly.address).toBe(256);
    expect(invOnly.barcode).toBe('AA001L8');
    expect(invOnly.mount_state).toBe('loaded');
    expect(invOnly.service_state).toBe('unknown');
    expect(invOnly.handoff_phase).toBeNull();
    expect('owner' in invOnly).toBe(false);
    expect('owner_epoch' in invOnly).toBe(false);

    // 2. Runtime-only response: has service_state/state, no mount_state/address/barcode -> mount_state = unknown
    const runtimeOnly = normalizeDriveItem(
      {
        serial: 'DRV-RT',
        state: 'ready',
      },
      'LIB-A',
    );
    expect(runtimeOnly.mount_state).toBe('unknown');
    expect(runtimeOnly.service_state).toBe('ready');
    expect(runtimeOnly.address).toBeNull();
    expect(runtimeOnly.barcode).toBeNull();

    // 3. Handoff-phase response: preserves handoff_phase prominently
    const handoff = normalizeDriveItem(
      {
        serial: 'DRV-HO',
        address: 257,
        mount_state: 'empty',
        handoff_phase: 'releasing',
        service_state: 'unavailable',
      },
      'LIB-A',
    );
    expect(handoff.mount_state).toBe('empty');
    expect(handoff.handoff_phase).toBe('releasing');
    expect(handoff.service_state).toBe('unavailable');
  });
});
