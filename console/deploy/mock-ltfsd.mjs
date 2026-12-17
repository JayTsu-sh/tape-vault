#!/usr/bin/env node
/**
 * Stateful in-memory Mock ltfsd server for Tape Vault Management Console UI preview.
 * Showcases Section 7 AC01-AC16 scenarios out of the box.
 * Zero external dependencies (Node 22 built-in http/crypto). Not for production use.
 */
import http from 'node:http';
import crypto from 'node:crypto';

const PORT = Number(process.env.MOCK_LTFSD_PORT || 17400);
const HOST = process.env.MOCK_LTFSD_HOST || '0.0.0.0';

const NS_A = '11111111-1111-4111-8111-111111111111';
const NS_B = '22222222-2222-4222-8222-222222222222';
const LL_A1 = 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1';
const LL_A2 = 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa2';
const POOL_PA = 'bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb1';
const POOL_PA2 = 'bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb2';
const POOL_PB = 'bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb3';
const REPLICATED_POOL_R = 'dddddddd-dddd-4ddd-8ddd-ddddddddddd1';

const TB = 1_000_000_000_000;

function nowMs() {
  return Date.now();
}

function nowIso() {
  return new Date().toISOString();
}

function b64UrlDecode(s) {
  const pad = s.length % 4 === 0 ? '' : '='.repeat(4 - (s.length % 4));
  return Buffer.from(s.replace(/-/g, '+').replace(/_/g, '/') + pad, 'base64').toString('utf8');
}

function makeFingerprint(seed) {
  return crypto.createHash('sha256').update(String(seed)).digest('hex');
}

function makeTaskRecord({
  library_serial,
  namespace,
  epoch,
  operation,
  change,
  status,
  created_at_millis,
  completed_at_millis = null,
  owner_epoch = 1,
  result = null,
  stage = null,
  blocking_reason = null,
  waiting_shared_ie = false,
  logical_library = null,
  logical_library_name = null,
  progress = null,
}) {
  const request = {
    version: 1,
    library: library_serial,
    namespace,
    epoch,
    operation,
    change,
  };
  return {
    version: 1,
    library_serial,
    namespace,
    operation,
    epoch,
    request,
    fingerprint: makeFingerprint(`${library_serial}:${epoch}:${operation}`),
    status,
    created_at_millis,
    completed_at_millis,
    owner_epoch,
    result,
    stage,
    blocking_reason,
    waiting_shared_ie,
    logical_library,
    logical_library_name,
    progress,
  };
}

const DEFAULT_POOL_POLICY = {
  media_restriction: 'L8',
  mount_limit: 0,
  low_space_warning_enabled: true,
  low_space_warning_threshold: 0,
  no_space_warning_enabled: true,
};

const initialCollectedAt = new Date(nowMs() - 120_000).toISOString();

const state = {
  replicatedPools: [
    {
      id: REPLICATED_POOL_R,
      name: 'R',
      status: 'active',
      conflict_summary: null,
      created_at: new Date(nowMs() - 86400_000 * 5).toISOString(),
      members: [
        {
          pool_id: POOL_PA,
          pool_name: 'PA',
          library_serial: 'LIB-A',
          status: 'healthy',
          detail: null,
        },
        {
          pool_id: POOL_PB,
          pool_name: 'PB',
          library_serial: 'LIB-B',
          status: 'healthy',
          detail: null,
        },
      ],
    },
  ],
  libraries: {
    'LIB-A': {
      library_serial: 'LIB-A',
      changer_serial: 'LIB-A',
      name: '库 A',
      namespace: NS_A,
      epoch: 3,
      model: 'IBM 3555-L3A TS4300',
      firmware: 'J4K0',
      logical_partitioning_enabled: true,
      inventory_state: 'current',
      inventory_collected_at: initialCollectedAt,
      layout_complete: true,
      drive_serials: ['D1', 'D2', 'D3'],
      all_storage_slots: [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12],
      all_ie_slots: [1, 2],
      handoff: null,
      handoffs: {},
      logicalLibraries: [
        {
          id: LL_A1,
          name: 'A1',
          revision: 2,
          resources: {
            drives: ['D1'],
            storage_slots: [1, 2, 3, 4],
          },
          created_at_ms: nowMs() - 86400_000 * 10,
          updated_at_ms: nowMs() - 3600_000 * 5,
        },
        {
          id: LL_A2,
          name: 'A2',
          revision: 1,
          resources: {
            drives: ['D2'],
            storage_slots: [5, 6, 7, 8],
          },
          created_at_ms: nowMs() - 86400_000 * 6,
          updated_at_ms: nowMs() - 86400_000 * 2,
        },
      ],
      logicalChanges: {},
      logicalRequests: {},
      drives: [
        {
          serial: 'D1',
          library_serial: 'LIB-A',
          address: 256,
          mount_state: 'loaded',
          service_state: 'ready',
          state: 'ready',
          barcode: 'AA003L8',
          loaded_barcode: 'AA003L8',
          volume: 'AA003L8',
          logical_library_id: LL_A1,
          logical_library_name: 'A1',
          observed_at: initialCollectedAt,
          handoff_phase: null,
          recall: null,
        },
        {
          serial: 'D2',
          library_serial: 'LIB-A',
          address: 257,
          mount_state: 'empty',
          service_state: 'idle',
          state: 'idle',
          barcode: null,
          loaded_barcode: null,
          volume: null,
          logical_library_id: LL_A2,
          logical_library_name: 'A2',
          observed_at: initialCollectedAt,
          handoff_phase: null,
          recall: null,
        },
        {
          serial: 'D3',
          library_serial: 'LIB-A',
          address: 258,
          mount_state: 'empty',
          service_state: 'idle',
          state: 'idle',
          barcode: null,
          loaded_barcode: null,
          volume: null,
          logical_library_id: null,
          logical_library_name: null,
          observed_at: initialCollectedAt,
          handoff_phase: null,
          recall: null,
        },
      ],
      drivePolicies: {
        D1: { revision: 2, enabled: true, role: 'mrg' },
        D2: { revision: 1, enabled: true, role: 'mrg' },
        D3: { revision: 0, enabled: true, role: 'mr' },
      },
      pools: [
        {
          id: POOL_PA,
          library_serial: 'LIB-A',
          name: 'PA',
          logical_library: LL_A1,
          logical_library_id: LL_A1,
          logical_library_name: 'A1',
          file_limit: 200000,
          revision: 3,
          policy: { ...DEFAULT_POOL_POLICY },
          created_at_millis: nowMs() - 86400_000 * 9,
          created_at: new Date(nowMs() - 86400_000 * 9).toISOString(),
          updated_at_ms: nowMs() - 3600_000 * 3,
        },
        {
          id: POOL_PA2,
          library_serial: 'LIB-A',
          name: 'PA2',
          logical_library: LL_A2,
          logical_library_id: LL_A2,
          logical_library_name: 'A2',
          file_limit: 100000,
          revision: 1,
          policy: { ...DEFAULT_POOL_POLICY },
          created_at_millis: nowMs() - 86400_000 * 5,
          created_at: new Date(nowMs() - 86400_000 * 5).toISOString(),
          updated_at_ms: nowMs() - 86400_000,
        },
      ],
      poolCreates: {},
      tapes: [
        {
          barcode: 'AA001L8',
          library_serial: 'LIB-A',
          purpose: 'data',
          presence: 'observed',
          media_type: 'LTO-8',
          status: 'online',
          online: true,
          blacklisted: false,
          location: { kind: 'shared_ie', slot_number: 1, address: 1, label: '共享 I/E · 01' },
          location_kind: 'shared_ie',
          address: 1,
          pool_id: POOL_PA,
          pool_name: 'PA',
          logical_library_id: LL_A1,
          logical_library_name: 'A1',
          assignment: {
            library: 'LIB-A',
            namespace: NS_A,
            pool: POOL_PA,
            barcode: 'AA001L8',
            volume: '99999999-1111-4111-8111-000000000001',
            revision: 4,
            online: true,
            blacklisted: false,
          },
          usable: 10 * TB,
          used: 4 * TB,
          available: 6 * TB,
          capacity_source: 'mam',
          capacity: { total_bytes: 10 * TB, used_bytes: 4 * TB, remaining_bytes: 6 * TB },
          reclaimable_bytes: 500_000_000_000,
          policy: { revision: 1, online: true, blacklisted: false },
          observation: { observed_at: initialCollectedAt },
        },
        {
          barcode: 'AA002L8',
          library_serial: 'LIB-A',
          purpose: 'data',
          presence: 'observed',
          media_type: 'LTO-8',
          status: 'online',
          online: true,
          blacklisted: false,
          location: { kind: 'shared_ie', slot_number: 2, address: 2, label: '共享 I/E · 02' },
          location_kind: 'shared_ie',
          address: 2,
          pool_id: POOL_PA,
          pool_name: 'PA',
          logical_library_id: LL_A1,
          logical_library_name: 'A1',
          assignment: {
            library: 'LIB-A',
            namespace: NS_A,
            pool: POOL_PA,
            barcode: 'AA002L8',
            volume: '99999999-1111-4111-8111-000000000002',
            revision: 2,
            online: true,
            blacklisted: false,
          },
          usable: 10 * TB,
          used: 6 * TB,
          available: 4 * TB,
          capacity_source: 'mam',
          capacity: { total_bytes: 10 * TB, used_bytes: 6 * TB, remaining_bytes: 4 * TB },
          reclaimable_bytes: 1_200_000_000_000,
          policy: { revision: 1, online: true, blacklisted: false },
          observation: { observed_at: initialCollectedAt },
        },
        {
          // Capacity unknown -> PA coverage is 2/3, 20 TB total per AC08
          barcode: 'AA003L8',
          library_serial: 'LIB-A',
          purpose: 'data',
          presence: 'observed',
          media_type: 'LTO-8',
          status: 'online',
          online: true,
          blacklisted: false,
          location: { kind: 'drive', address: 256, drive_serial: 'D1', label: '驱动器 D1' },
          location_kind: 'drive',
          address: 256,
          pool_id: POOL_PA,
          pool_name: 'PA',
          logical_library_id: LL_A1,
          logical_library_name: 'A1',
          assignment: {
            library: 'LIB-A',
            namespace: NS_A,
            pool: POOL_PA,
            barcode: 'AA003L8',
            volume: '99999999-1111-4111-8111-000000000003',
            revision: 3,
            online: true,
            blacklisted: false,
          },
          usable: null,
          used: null,
          available: null,
          capacity_source: null,
          capacity: null,
          reclaimable_bytes: null,
          policy: { revision: 1, online: true, blacklisted: false },
          observation: { observed_at: initialCollectedAt },
        },
        {
          // not_observed (本次未发现) but still pooled in PA per AC07
          barcode: 'AA004L8',
          library_serial: 'LIB-A',
          purpose: 'data',
          presence: 'not_observed',
          media_type: 'LTO-8',
          status: 'offline',
          online: false,
          blacklisted: false,
          offline_message: '本次盘点未发现该介质，保留原磁带池归属',
          disabled_reason: '本次盘点未发现',
          location: { kind: 'unknown', label: '未知' },
          location_kind: 'unknown',
          address: null,
          pool_id: POOL_PA,
          pool_name: 'PA',
          logical_library_id: LL_A1,
          logical_library_name: 'A1',
          assignment: {
            library: 'LIB-A',
            namespace: NS_A,
            pool: POOL_PA,
            barcode: 'AA004L8',
            volume: '99999999-1111-4111-8111-000000000004',
            revision: 2,
            online: false,
            blacklisted: false,
          },
          usable: null,
          used: null,
          available: null,
          capacity_source: null,
          capacity: null,
          reclaimable_bytes: null,
          policy: { revision: 2, online: false, blacklisted: false, offline_message: '本次盘点未发现' },
          observation: { observed_at: initialCollectedAt },
        },
        {
          // Cleaning tape per AC07
          barcode: 'CLN001L8',
          library_serial: 'LIB-A',
          purpose: 'cleaning',
          cleaning: true,
          presence: 'observed',
          media_type: 'CLN',
          status: 'unassigned',
          online: true,
          blacklisted: false,
          location: { kind: 'slot', slot_number: 4, address: 4, label: '存储槽 04' },
          location_kind: 'slot',
          address: 4,
          pool_id: null,
          pool_name: null,
          logical_library_id: LL_A1,
          logical_library_name: 'A1',
          assignment: null,
          usable: null,
          used: null,
          available: null,
          capacity_source: null,
          capacity: null,
          reclaimable_bytes: null,
          policy: { revision: 0, online: true, blacklisted: false },
          observation: { observed_at: initialCollectedAt },
        },
        {
          barcode: 'AA005L8',
          library_serial: 'LIB-A',
          purpose: 'data',
          presence: 'observed',
          media_type: 'LTO-8',
          status: 'online',
          online: true,
          blacklisted: false,
          location: { kind: 'slot', slot_number: 5, address: 5, label: '存储槽 05' },
          location_kind: 'slot',
          address: 5,
          pool_id: POOL_PA2,
          pool_name: 'PA2',
          logical_library_id: LL_A2,
          logical_library_name: 'A2',
          assignment: {
            library: 'LIB-A',
            namespace: NS_A,
            pool: POOL_PA2,
            barcode: 'AA005L8',
            volume: '99999999-1111-4111-8111-000000000005',
            revision: 1,
            online: true,
            blacklisted: false,
          },
          usable: 18 * TB,
          used: 2 * TB,
          available: 16 * TB,
          capacity_source: 'mam',
          capacity: { total_bytes: 18 * TB, used_bytes: 2 * TB, remaining_bytes: 16 * TB },
          reclaimable_bytes: 0,
          policy: { revision: 1, online: true, blacklisted: false },
          observation: { observed_at: initialCollectedAt },
        },
        {
          barcode: 'AA006L8',
          library_serial: 'LIB-A',
          purpose: 'data',
          presence: 'observed',
          media_type: 'LTO-8',
          status: 'unassigned',
          online: true,
          blacklisted: false,
          location: { kind: 'slot', slot_number: 9, address: 9, label: '存储槽 09' },
          location_kind: 'slot',
          address: 9,
          pool_id: null,
          pool_name: null,
          logical_library_id: null,
          logical_library_name: null,
          assignment: null,
          usable: 18 * TB,
          used: 0,
          available: 18 * TB,
          capacity_source: 'mam',
          capacity: { total_bytes: 18 * TB, used_bytes: 0, remaining_bytes: 18 * TB },
          reclaimable_bytes: 0,
          policy: { revision: 0, online: true, blacklisted: false },
          observation: { observed_at: initialCollectedAt },
        },
      ],
      tasks: [
        // AC14: Waiting task for AA005L8 (logical A2) blocked because 库 A shared I/E slots are both occupied
        makeTaskRecord({
          library_serial: 'LIB-A',
          namespace: NS_A,
          epoch: 3,
          operation: 'cccccccc-cccc-4ccc-8ccc-000000000001',
          change: {
            kind: 'media-move',
            barcode: 'AA005L8',
            destination: 'ieslot',
            logical_library: LL_A2,
            pool: POOL_PA2,
          },
          status: 'running',
          created_at_millis: nowMs() - 180_000,
          completed_at_millis: null,
          owner_epoch: 1,
          result: null,
          stage: '等待可用位置',
          blocking_reason: '库 A 的共享进出口暂无空位',
          waiting_shared_ie: true,
          logical_library: LL_A2,
          logical_library_name: 'A2',
          progress: {
            stage: '等待可用位置',
            blocking_reason: '库 A 的共享进出口暂无空位',
            waiting_shared_ie: true,
          },
        }),
        makeTaskRecord({
          library_serial: 'LIB-A',
          namespace: NS_A,
          epoch: 3,
          operation: 'cccccccc-cccc-4ccc-8ccc-000000000002',
          change: { kind: 'media-validate', barcode: 'AA001L8', pool: POOL_PA },
          status: 'queued',
          created_at_millis: nowMs() - 90_000,
          completed_at_millis: null,
          owner_epoch: 0,
          result: null,
          stage: '排队等待执行',
        }),
        makeTaskRecord({
          library_serial: 'LIB-A',
          namespace: NS_A,
          epoch: 3,
          operation: 'cccccccc-cccc-4ccc-8ccc-000000000003',
          change: { kind: 'library-rescan' },
          status: 'succeeded',
          created_at_millis: nowMs() - 600_000,
          completed_at_millis: nowMs() - 585_000,
          owner_epoch: 1,
          result: { scanned_slots: 12, scanned_drives: 3, observed_tapes: 6 },
          stage: '已完成',
        }),
      ],
    },
    'LIB-B': {
      library_serial: 'LIB-B',
      changer_serial: 'LIB-B',
      name: '库 B',
      namespace: NS_B,
      epoch: 1,
      model: 'IBM 3555-L3A TS4300',
      firmware: 'J4K0',
      logical_partitioning_enabled: false,
      inventory_state: 'current',
      inventory_collected_at: initialCollectedAt,
      layout_complete: true,
      drive_serials: ['DB1'],
      all_storage_slots: [1, 2, 3, 4],
      all_ie_slots: [1],
      handoff: null,
      handoffs: {},
      logicalLibraries: [],
      logicalChanges: {},
      logicalRequests: {},
      drives: [
        {
          serial: 'DB1',
          library_serial: 'LIB-B',
          address: 256,
          mount_state: 'empty',
          service_state: 'idle',
          state: 'idle',
          barcode: null,
          loaded_barcode: null,
          volume: null,
          logical_library_id: null,
          logical_library_name: null,
          observed_at: initialCollectedAt,
          handoff_phase: null,
          recall: null,
        },
      ],
      drivePolicies: {
        DB1: { revision: 0, enabled: true, role: 'mrg' },
      },
      pools: [
        {
          id: POOL_PB,
          library_serial: 'LIB-B',
          name: 'PB',
          logical_library: null,
          logical_library_id: null,
          logical_library_name: null,
          file_limit: 200000,
          revision: 1,
          policy: { ...DEFAULT_POOL_POLICY },
          created_at_millis: nowMs() - 86400_000 * 7,
          created_at: new Date(nowMs() - 86400_000 * 7).toISOString(),
          updated_at_ms: nowMs() - 86400_000,
        },
      ],
      poolCreates: {},
      tapes: [
        {
          // Same barcode as in 库 A -> independent record in 库 B per AC02
          barcode: 'AA001L8',
          library_serial: 'LIB-B',
          purpose: 'data',
          presence: 'observed',
          media_type: 'LTO-8',
          status: 'online',
          online: true,
          blacklisted: false,
          location: { kind: 'slot', slot_number: 1, address: 1, label: '存储槽 01' },
          location_kind: 'slot',
          address: 1,
          pool_id: POOL_PB,
          pool_name: 'PB',
          logical_library_id: null,
          logical_library_name: null,
          assignment: {
            library: 'LIB-B',
            namespace: NS_B,
            pool: POOL_PB,
            barcode: 'AA001L8',
            volume: '99999999-2222-4222-8222-000000000001',
            revision: 1,
            online: true,
            blacklisted: false,
          },
          usable: 18 * TB,
          used: 5 * TB,
          available: 13 * TB,
          capacity_source: 'mam',
          capacity: { total_bytes: 18 * TB, used_bytes: 5 * TB, remaining_bytes: 13 * TB },
          reclaimable_bytes: 0,
          policy: { revision: 1, online: true, blacklisted: false },
          observation: { observed_at: initialCollectedAt },
        },
      ],
      tasks: [
        makeTaskRecord({
          library_serial: 'LIB-B',
          namespace: NS_B,
          epoch: 1,
          operation: 'cccccccc-cccc-4ccc-8ccc-000000000010',
          change: { kind: 'library-rescan' },
          status: 'succeeded',
          created_at_millis: nowMs() - 540_000,
          completed_at_millis: nowMs() - 530_000,
          owner_epoch: 1,
          result: { scanned_slots: 4, scanned_drives: 1, observed_tapes: 1 },
          stage: '已完成',
        }),
      ],
    },
  },
};

// Capture the same tape identity used to admit a normal waiting task.
for (const lib of Object.values(state.libraries)) {
  for (const task of lib.tasks.filter((item) => item.waiting_shared_ie)) {
    const change = task.request.change;
    const tape = lib.tapes.find((item) => item.barcode === change.barcode);
    if (tape) Object.assign(change, {
      source: tape.address,
      pool: tape.pool_id ?? tape.assignment?.pool ?? null,
      volume: tape.assignment?.volume ?? null,
      revision: tape.assignment?.revision ?? null,
    });
  }
}

const initialRevision = '00000000-0000-0000-0000-000000000000';
const available = new Map();
const membershipReceipts = new Map();
for (const [letter, count] of [['C', 2], ['D', 1]]) {
  const lib = structuredClone(state.libraries['LIB-B']);
  const serial = 'DEMO-LIB-' + letter;
  const drives = Array.from({ length: count }, (_, i) => ({
    ...lib.drives[0], serial: 'DEMO-' + letter + '0' + (i + 1), library_serial: serial, address: 256 + i,
  }));
  available.set(serial, {
    ...lib, library_serial: serial, changer_serial: serial, name: '带库 ' + letter, namespace: crypto.randomUUID(),
    drives, drive_serials: drives.map(d => d.serial),
    drivePolicies: Object.fromEntries(drives.map(d => [d.serial, { ...lib.drivePolicies.DB1 }])),
    pools: [], tasks: [], tapes: [],
  });
}

async function changeMembership(req, res, target) {
  const add = target === null;
  let body;
  try { body = await readBody(req); } catch { return sendJson(res, 400, { error: 'invalid_json' }); }
  const { library_serial: serial, name, operation, membership_revision: revision } = body || {};
  const namespace = req.headers['x-tapers-catalog-namespace'];
  if (body?.version !== 1 || !/^[a-z0-9_-]{1,64}$/i.test(serial || '') ||
      (!add && (serial !== target || name !== undefined)) || req.headers['x-tapers-logical-library'] ||
      !/^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i.test(operation || '') || operation === initialRevision ||
      (name !== undefined && (typeof name !== 'string' || !name.trim() || name !== name.trim() || name.length > 64))) {
    return sendJson(res, 400, { error: 'invalid_request' });
  }
  const key = JSON.stringify([add, namespace, body]);
  const previous = membershipReceipts.get(operation);
  if (previous) {
    return previous.key === key ? sendJson(res, 200, previous.receipt) : sendJson(res, 409, { error: 'request_conflict' });
  }
  const lib = add ? available.get(serial) : Object.hasOwn(state.libraries, serial) && state.libraries[serial];
  if (!lib || (lib.membership_revision ?? initialRevision) !== revision) {
    return sendJson(res, 409, { error: 'membership_changed', detail: '纳管状态已变化，请刷新核对' });
  }
  if (namespace !== lib.namespace) return sendJson(res, 409, { error: 'namespace_changed' });
  if (add) {
    lib.name = name || serial;
    state.libraries[serial] = lib;
    available.delete(serial);
  } else {
    if (lib.pools.length || lib.logicalLibraries.length || lib.tasks.some(t => ['running', 'queued'].includes(t.status))) {
      return sendJson(res, 409, { error: 'library_busy', detail: '仍有关联资源或未结束的任务' });
    }
    available.set(serial, lib);
    delete state.libraries[serial];
  }
  lib.membership_revision = operation;
  const receipt = { version: 1, operation, library_serial: serial, managed: add, registration_pending: false };
  membershipReceipts.set(operation, { key, receipt });
  return sendJson(res, 200, receipt);
}

function computeUnallocated(lib) {
  const usedDrives = new Set();
  const usedStorage = new Set();
  for (const ll of lib.logicalLibraries) {
    (ll.resources?.drives || []).forEach((d) => usedDrives.add(d));
    (ll.resources?.storage_slots || []).forEach((s) => usedStorage.add(s));
  }
  return {
    drives: lib.drive_serials.filter((d) => !usedDrives.has(d)),
    storage_slots: lib.all_storage_slots.filter((s) => !usedStorage.has(s)),
  };
}

function buildStorageSlots(lib) {
  const llBySlot = new Map();
  for (const ll of lib.logicalLibraries) {
    for (const s of ll.resources?.storage_slots || []) {
      llBySlot.set(s, { id: ll.id, name: ll.name });
    }
  }
  const tapeBySlot = new Map();
  for (const t of lib.tapes) {
    if (
      t.presence === 'observed' &&
      (t.location_kind === 'slot' || t.location?.kind === 'slot' || t.location?.kind === 'homeslot') &&
      typeof t.address === 'number'
    ) {
      tapeBySlot.set(t.address, t);
    }
  }
  return lib.all_storage_slots.map((addr, idx) => {
    const ll = llBySlot.get(addr) || null;
    const tape = tapeBySlot.get(addr) || null;
    const status = tape ? (tape.purpose === 'cleaning' ? 'cleaning' : 'data') : 'empty';
    return {
      address: addr,
      display_index: idx + 1,
      status,
      barcode: tape ? tape.barcode : null,
      logical_library_id: ll ? ll.id : null,
      logical_library_name: ll ? ll.name : null,
    };
  });
}

function buildSharedIeSlots(lib) {
  const tapeByIe = new Map();
  for (const t of lib.tapes) {
    if (
      t.presence === 'observed' &&
      (t.location_kind === 'shared_ie' ||
        t.location?.kind === 'shared_ie' ||
        t.location?.kind === 'ieslot') &&
      typeof t.address === 'number'
    ) {
      tapeByIe.set(t.address, t);
    }
  }
  return lib.all_ie_slots.map((addr, idx) => {
    const tape = tapeByIe.get(addr) || null;
    const status = tape ? (tape.purpose === 'cleaning' ? 'cleaning' : 'data') : 'empty';
    return {
      address: addr,
      display_index: idx + 1,
      status,
      barcode: tape ? tape.barcode : null,
      pool_id: tape ? tape.pool_id || tape.assignment?.pool || null : null,
      pool_name: tape ? tape.pool_name || null : null,
      logical_library_id: tape ? tape.logical_library_id || null : null,
      logical_library_name: tape ? tape.logical_library_name || null : null,
    };
  });
}

function buildLibrarySummary(lib) {
  const storageSlots = buildStorageSlots(lib);
  const sharedIeSlots = buildSharedIeSlots(lib);
  const observedTapeCount = lib.tapes.filter((t) => t.presence === 'observed').length;
  return {
    version: 1,
    library_serial: lib.library_serial,
    changer_serial: lib.changer_serial,
    membership_revision: lib.membership_revision ?? initialRevision,
    serial: lib.library_serial,
    name: lib.name,
    model: lib.model,
    firmware_version: lib.firmware,
    scsi_firmware_revision: lib.firmware,
    namespace: lib.namespace,
    epoch: lib.epoch,
    logical_partitioning_enabled: lib.logical_partitioning_enabled,
    logical_library_count: lib.logicalLibraries.length,
    inventory_state: lib.inventory_state,
    inventory_collected_at: lib.inventory_collected_at,
    inventory_observation: { observed_at: lib.inventory_collected_at },
    layout_complete: lib.layout_complete,
    drive_serials: lib.drive_serials,
    num_of_drives: lib.drive_serials.length,
    drive_count: lib.drive_serials.length,
    num_of_slots: lib.all_storage_slots.length,
    storage_slot_count: lib.all_storage_slots.length,
    num_of_ieslots: lib.all_ie_slots.length,
    ie_slot_count: lib.all_ie_slots.length,
    num_of_volumes: observedTapeCount,
    tape_count: observedTapeCount,
    pool_count: lib.pools.length,
    storage_slots: storageSlots,
    shared_ie_slots: sharedIeSlots,
    robot_media: [],
    handoff: lib.handoff,
  };
}

function scheduleTaskProgress(lib, task, onComplete) {
  setTimeout(() => {
    if (task.status === 'queued') {
      task.status = 'running';
      task.stage = '执行中';
    }
  }, 1200);
  setTimeout(() => {
    if (task.status === 'queued' || task.status === 'running') {
      try {
        const result = onComplete ? onComplete() : { ok: true };
        task.status = 'succeeded';
        task.stage = '已完成';
        task.result = result;
        task.completed_at_millis = nowMs();
      } catch (err) {
        task.status = 'failed';
        task.stage = '执行失败';
        task.result = {
          error: 'operation_failed',
          detail: err instanceof Error ? err.message : String(err),
        };
        task.completed_at_millis = nowMs();
      }
    }
  }, 3200);
}

function sendJson(res, status, data) {
  const body = JSON.stringify(data);
  res.writeHead(status, { 'Content-Type': 'application/json; charset=utf-8' });
  res.end(body);
}

function readBody(req) {
  return new Promise((resolve, reject) => {
    let raw = '';
    req.on('data', (chunk) => {
      raw += chunk;
    });
    req.on('end', () => {
      if (!raw) return resolve({});
      try {
        resolve(JSON.parse(raw));
      } catch {
        reject(new Error('Invalid JSON'));
      }
    });
    req.on('error', reject);
  });
}

function moveMockTape(lib, change) {
  const tape = lib.tapes.find((t) => t.barcode === change.barcode);
  if (!tape) throw Error('磁带位置或介质已变化，请刷新后重新确认');
  {
    const dest = change.destination || 'homeslot';
    if (topology && tape.location_kind === 'drive') throw Error('请先从驱动器卸载磁带');
    if (dest === 'ieslot' || dest === 'shared_ie') {
      const freeIe = buildSharedIeSlots(lib).find((s) => s.status === 'empty');
      if (!freeIe) throw Error('共享进出口已满');
      if(tape.location_kind==='slot')tape.home=tape.address;
      const addr = freeIe.address;
      const idxStr = String(addr).padStart(2, '0');
      tape.location = { kind: 'shared_ie', slot_number: addr, address: addr, label: `共享 I/E · ${idxStr}` };
      tape.location_kind = 'shared_ie';
      tape.address = addr;
    } else {
      const freeSlot = buildStorageSlots(lib).find(s => s.status === 'empty' && s.address === tape.home &&
        (!tape.logical_library_id || tape.logical_library_id===s.logical_library_id));
      if (!freeSlot) throw Error('没有可用归位槽');
      const addr = freeSlot.address;
      const idxStr = String(addr).padStart(2, '0');
      tape.location = { kind: 'slot', slot_number: addr, address: addr, label: `存储槽 ${idxStr}` };
      tape.location_kind = 'slot';
      tape.address = addr;
    }
  }
  return { barcode: change.barcode, destination: change.destination };
}

function resumeSharedIeTasks(lib) {
  const queue = lib.tasks.filter((task) => task.status === 'running' && task.waiting_shared_ie).reverse();
  for (const task of queue) {
    if (!buildSharedIeSlots(lib).some((slot) => slot.status === 'empty')) break;
    const change = task.request.change;
    task.waiting_shared_ie = false;
    task.blocking_reason = null;
    task.progress = null;
    try {
      const reason = topology?.scopeBlock(lib, change);
      if (reason) throw Error(reason);
      // Applying the move synchronously claims the free slot before the next task.
      task.result = moveMockTape(lib, change);
      task.status = 'succeeded';
      task.stage = '已完成';
    } catch (error) {
      task.status = 'failed';
      task.stage = '执行失败';
      task.result = { error: 'operation_failed', detail: error.message };
    }
    task.completed_at_millis = nowMs();
  }
}

function handleAdmitTask(lib, envelope, res) {
  const op = envelope.operation || crypto.randomUUID();
  const epoch = envelope.epoch ?? lib.epoch;
  const existing = lib.tasks.find((t) => t.operation === op && t.epoch === epoch);
  if (existing) {
    return sendJson(res, existing.status === 'queued' ? 202 : 200, existing);
  }
  const change = envelope.change || {};
  const kind = change.kind || 'library-rescan';

  const denied = topology?.scopeBlock(lib, change);
  if (denied) return sendJson(res,409,{error:'logical_scope_required',detail:denied});

  // If moving to ieslot and all shared I/E slots are occupied, keep task waiting (AC14)
  if (kind === 'media-move' && (change.destination === 'ieslot' || change.destination === 'shared_ie')) {
    const sharedIe = buildSharedIeSlots(lib);
    const freeIe = sharedIe.find((s) => s.status === 'empty');
    if (!freeIe) {
      const waitingTask = makeTaskRecord({
        library_serial: lib.library_serial,
        namespace: lib.namespace,
        epoch,
        operation: op,
        change,
        status: 'running',
        created_at_millis: nowMs(),
        completed_at_millis: null,
        owner_epoch: 1,
        result: null,
        stage: '等待可用位置',
        blocking_reason: `${lib.name} 的共享进出口暂无空位`,
        waiting_shared_ie: true,
        progress: {
          stage: '等待可用位置',
          blocking_reason: `${lib.name} 的共享进出口暂无空位`,
          waiting_shared_ie: true,
        },
      });
      lib.tasks.unshift(waitingTask);
      return sendJson(res, 202, waitingTask);
    }
  }

  const task = makeTaskRecord({
    library_serial: lib.library_serial,
    namespace: lib.namespace,
    epoch,
    operation: op,
    change,
    status: 'queued',
    created_at_millis: nowMs(),
    completed_at_millis: null,
    owner_epoch: 0,
    result: null,
    stage: '排队等待执行',
  });
  lib.tasks.unshift(task);

  scheduleTaskProgress(lib, task, () => {
    const blocked = topology?.scopeBlock(lib, change);
    if (blocked) throw Error(blocked);
    if (kind === 'library-rescan') {
      lib.inventory_collected_at = nowIso();
      lib.inventory_state = 'current';
      return {
        scanned_slots: lib.all_storage_slots.length,
        scanned_drives: lib.drive_serials.length,
        observed_tapes: lib.tapes.filter((t) => t.presence === 'observed').length,
      };
    }
    if (topology && kind === 'media-move' && change.drive) return topology.transfer(lib, change);
    if (kind === 'drive' && change.serial) {
      if (topology && lib.drives.find(d=>d.serial===change.serial)?.barcode) throw Error('请先卸载磁带');
      const prev = lib.drivePolicies[change.serial] || { revision: 0, enabled: true, role: 'mrg' };
      const patch = change.patch || {};
      lib.drivePolicies[change.serial] = {
        revision: prev.revision + 1,
        enabled: typeof patch.enabled === 'boolean' ? patch.enabled : prev.enabled,
        role: typeof patch.role === 'string' ? patch.role : prev.role,
      };
      return { serial: change.serial, policy: lib.drivePolicies[change.serial] };
    }
    if (kind === 'pool' && (change.pool || change.id)) {
      const targetId = change.pool || change.id;
      const pool = lib.pools.find((p) => p.id === targetId);
      if (pool) {
        const patch = change.patch || {};
        if (patch.name) pool.name = patch.name;
        if (patch.file_limit) pool.file_limit = patch.file_limit;
        if (patch.media_restriction !== undefined) {
          pool.policy = { ...pool.policy, media_restriction: patch.media_restriction };
        }
        pool.revision += 1;
        pool.updated_at_ms = nowMs();
        return { pool };
      }
    }
    if (kind === 'pool-delete' && (change.pool || change.id)) {
      const targetId = change.pool || change.id;
      const idx = lib.pools.findIndex((p) => p.id === targetId);
      const hasTapes = lib.tapes.some((t) => (t.pool_id || t.assignment?.pool) === targetId);
      if (hasTapes) throw new Error('磁带池仍有归属磁带，禁止删除');
      if (idx >= 0) lib.pools.splice(idx, 1);
      return { deleted_pool: targetId };
    }
    if (kind === 'media-move' && change.barcode) {
      const result = moveMockTape(lib, change);
      if (change.destination === 'homeslot') resumeSharedIeTasks(lib);
      return result;
    }
    if (kind === 'media-assign' && change.barcode && change.pool) {
      const tape = lib.tapes.find((t) => t.barcode === change.barcode);
      const pool = lib.pools.find((p) => p.id === change.pool);
      if (!tape || !pool) throw Error('磁带或目标池不存在');
      if (tape.pool_id && tape.pool_id !== pool.id) throw Error('磁带已分配给其他存储池');
      preview?.checkAssignment(lib, tape, pool);
      {
        tape.pool_id = change.pool;
        tape.pool_name = pool ? pool.name : change.pool;
        tape.logical_library_id = pool?.logical_library_id ?? tape.logical_library_id ?? null;
        tape.logical_library_name = pool?.logical_library_name ?? tape.logical_library_name ?? null;
        tape.assignment = {
          library: lib.library_serial,
          namespace: lib.namespace,
          pool: change.pool,
          barcode: change.barcode,
          volume: tape.assignment?.volume || crypto.randomUUID(),
          revision: (tape.assignment?.revision || 0) + 1,
          online: true,
          blacklisted: false,
        };
        tape.status = 'online';
        tape.online = true;
      }
      preview?.refreshAssignments();
      return { barcode: change.barcode, pool: change.pool };
    }
    if (kind === 'media-unassign' && change.barcode) {
      const tape = lib.tapes.find((t) => t.barcode === change.barcode);
      if (tape) {
        tape.pool_id = null;
        tape.pool_name = null;
        tape.assignment = null;
        tape.status = 'unassigned';
      }
      preview?.refreshAssignments();
      return { barcode: change.barcode, unassigned: true };
    }
    if (kind === 'media-online' && change.barcode) {
      const tape = lib.tapes.find((t) => t.barcode === change.barcode);
      if (tape) {
        tape.status = 'online';
        tape.online = true;
        tape.policy = { ...tape.policy, online: true, revision: (tape.policy?.revision || 0) + 1 };
      }
      return { barcode: change.barcode, online: true };
    }
    if (kind === 'tape' && change.barcode) {
      const tape = lib.tapes.find((t) => t.barcode === change.barcode);
      if (tape) {
        const patch = change.patch || {};
        tape.policy = {
          ...tape.policy,
          ...patch,
          revision: (tape.policy?.revision || 0) + 1,
        };
        if (patch.blacklisted === true) {
          tape.status = 'blacklisted';
          tape.blacklisted = true;
          tape.online = false;
        } else if (patch.online === false) {
          tape.status = 'offline';
          tape.online = false;
        } else if (patch.online === true) {
          tape.status = 'online';
          tape.online = true;
        }
      }
      return { barcode: change.barcode, policy: tape?.policy };
    }
    if (kind === 'media-validate' && change.barcode) {
      return { barcode: change.barcode, label_ok: true, index_ok: true };
    }
    if (kind === 'media-reclaim' && change.barcode) {
      const tape = lib.tapes.find((t) => t.barcode === change.barcode);
      if (tape && typeof tape.usable === 'number') {
        tape.used = 0;
        tape.available = tape.usable;
        tape.capacity = { total_bytes: tape.usable, used_bytes: 0, remaining_bytes: tape.usable };
        tape.reclaimable_bytes = 0;
      }
      return { barcode: change.barcode, reclaimed: true };
    }
    return { kind, completed_at: nowIso() };
  });

  return sendJson(res, 202, task);
}

const topology = process.env.MOCK_UI_ROOT ? await import('./mock-topology.mjs') : null;
const preview = process.env.MOCK_UI_ROOT
  ? (await import('./mock-ui.mjs')).createPreview({
      root: process.env.MOCK_UI_ROOT, state, available, receipts:membershipReceipts,
      sendJson, readBody, makeTaskRecord,
    })
  : null;

const server = http.createServer(async (req, res) => {
  const urlObj = new URL(req.url || '/', `http://${req.headers.host || 'localhost'}`);
  const pathname = preview ? urlObj.pathname.slice(4) : urlObj.pathname;
  const method = req.method || 'GET';

  try {
    if (preview) {
      res.setHeader('X-Tape-Vault-Mode','mock');
      res.setHeader('Cache-Control','no-store');
      if (!urlObj.pathname.startsWith('/api/') || pathname.startsWith('/mock/')) {
        return await preview(req,res,urlObj);
      }
    }
    if (method === 'GET' && pathname === '/readyz') {
      return sendJson(res, 200, { ready: true, mode: 'fdb_writer_mock', business_ready: true });
    }

    if (method === 'GET' && pathname === '/cluster') {
      const libraries = Object.values(state.libraries).map((lib) => ({
        changer_serial: lib.changer_serial,
        serial: lib.library_serial,
        name: lib.name,
        model: lib.model,
        scsi_firmware_revision: lib.firmware,
        drive_serials: lib.drive_serials,
        num_of_drives: lib.drive_serials.length,
        num_of_slots: lib.all_storage_slots.length,
        num_of_ieslots: lib.all_ie_slots.length,
      }));
      return sendJson(res, 200, {
        id: 1,
        role: 'Leader',
        leader: 1,
        term: 5,
        applied_index: 128,
        default_library: 'LIB-A',
        libraries,
      });
    }

    if (method === 'POST' && pathname === '/admin/libraries') return await changeMembership(req, res, null);
    const removeLibrary = pathname.match(/^\/admin\/libraries\/([^/]+)$/);
    if (method === 'DELETE' && removeLibrary) return await changeMembership(req, res, decodeURIComponent(removeLibrary[1]));
    if (method === 'GET' && pathname === '/admin/libraries') {
      const scope = urlObj.searchParams.get('scope') ?? 'managed';
      if (!['managed', 'available'].includes(scope) || (scope === 'available' && urlObj.searchParams.has('library'))) {
        return sendJson(res, 400, { error: 'invalid_scope' });
      }
      if (scope === 'available') {
        return sendJson(res, 200, { version: 1, items: Array.from(available.values(), buildLibrarySummary) });
      }
      const filterSerial = urlObj.searchParams.get('library');
      const libs = filterSerial
        ? Object.values(state.libraries).filter((l) => l.library_serial === filterSerial)
        : Object.values(state.libraries);
      const items = libs.map(buildLibrarySummary);
      return sendJson(res, 200, { version: 1, libraries: items, items });
    }

    if (method === 'GET' && pathname === '/admin/tapes') {
      const items = Object.values(state.libraries).flatMap((lib) =>
        lib.tapes.map((t) => ({ ...t, library_serial: lib.library_serial })),
      );
      return sendJson(res, 200, { version: 1, tapes: items, items, next: null });
    }

    // Replicated Pools (AC08)
    if (method === 'GET' && pathname === '/admin/replicated-pools') {
      return sendJson(res, 200, {
        version: 1,
        items: state.replicatedPools,
        replicated_pools: state.replicatedPools,
      });
    }

    const repPoolMatch = pathname.match(/^\/admin\/replicated-pools\/([^/]+)$/);
    if (method === 'GET' && repPoolMatch) {
      const targetId = decodeURIComponent(repPoolMatch[1]);
      const found = state.replicatedPools.find((r) => r.id === targetId || r.name === targetId);
      if (!found) {
        return sendJson(res, 404, { error: 'replicated_pool_not_found', detail: '未找到指定的多副本池' });
      }
      return sendJson(res, 200, found);
    }

    // Library-scoped routes: /libraries/{serial}/admin/...
    const libMatch = pathname.match(/^\/libraries\/([^/]+)\/admin(\/.*)$/);
    if (!libMatch) {
      return sendJson(res, 404, { error: 'not_found', detail: `未匹配的演示路由: ${method} ${pathname}` });
    }
    const serial = decodeURIComponent(libMatch[1]);
    const sub = libMatch[2];
    const lib = state.libraries[serial];
    if (!lib) {
      return sendJson(res, 404, { error: 'library_not_found', detail: `带库 ${serial} 未配置` });
    }

    if (method === 'GET' && sub === '/context') {
      return sendJson(res, 200, {
        version: 1,
        library_serial: serial,
        namespace: lib.namespace,
        epoch: lib.epoch,
        accepting_epoch: lib.epoch,
        window: { first_retained: 1, accepting: lib.epoch },
      });
    }

    if (method === 'GET' && sub === '/library') {
      const summary = buildLibrarySummary(lib);
      const detailObj = {
        ...summary,
        inventory: {
          observed_at: lib.inventory_collected_at,
          drives: lib.drives.map(d=>({...d,enabled:lib.drivePolicies[d.serial]?.enabled ?? true})),
          volumes: lib.tapes,
          slot_layout: {
            storage_slots: summary.storage_slots,
            shared_ie_slots: summary.shared_ie_slots,
          },
        },
      };
      return sendJson(res, 200, {
        version: 1,
        library_serial: serial,
        namespace: lib.namespace,
        library: detailObj,
        ...detailObj,
      });
    }

    if (method === 'POST' && sub === '/library/rescan') {
      const body = await readBody(req);
      return handleAdmitTask(lib, { ...body, change: body.change || { kind: 'library-rescan' } }, res);
    }

    const handoffMatch = sub.match(/^\/library\/handoffs\/([^/]+)$/);
    if (handoffMatch) {
      const op = handoffMatch[1];
      if (method === 'GET') {
        const rec = lib.handoffs[op];
        if (!rec) return sendJson(res, 404, { error: '带库交还或接管请求不存在' });
        return sendJson(res, 200, rec);
      }
      if (method === 'PUT') {
        const body = await readBody(req);
        const isRelease = body.action === 'release';
        const rec = {
          operation: op,
          library_serial: serial,
          namespace: lib.namespace,
          action: body.action,
          release: isRelease ? null : body.release || null,
          phase: isRelease ? 'releasing' : 'loading',
          updated_at_ms: nowMs(),
        };
        lib.handoffs[op] = rec;
        lib.handoff = rec;
        setTimeout(() => {
          rec.phase = isRelease ? 'released' : 'online';
          rec.updated_at_ms = nowMs();
        }, 2500);
        return sendJson(res, 202, rec);
      }
    }

    // Logical Libraries (ONLY drives and storage_slots — NEVER ie_slots per Section 1 & AC13/AC16)
    if (sub === '/logical-libraries') {
      if (method === 'GET') {
        return sendJson(res, 200, {
          version: 1,
          library_serial: serial,
          namespace: lib.namespace,
          logical_partitioning_enabled: lib.logical_partitioning_enabled,
          logical_libraries: lib.logicalLibraries,
          items: lib.logicalLibraries,
          unallocated: computeUnallocated(lib),
          unallocated_resources: computeUnallocated(lib),
          creation_blocked_reason: topology?.creationBlock(lib),
          eligible_resources: topology?.eligibleResources(lib, computeUnallocated(lib)),
          inventory_state: lib.inventory_state,
          inventory_collected_at: lib.inventory_collected_at,
        });
      }
      if (method === 'POST') {
        const body = await readBody(req);
        const id = body.id || crypto.randomUUID();
        const fingerprint = JSON.stringify(body);
        const saved = lib.logicalRequests[id];
        if (saved) return saved.fingerprint === fingerprint && saved.method === 'POST'
          ? sendJson(res, 200, saved.receipt)
          : sendJson(res, 409, { error: 'logical_library_conflict' });
        if (lib.logicalLibraries.some((item) => item.id === id))
          return sendJson(res, 409, { error: 'logical_library_conflict' });
        const reason = topology?.creationBlock(lib) ||
          topology?.validateAllocation(lib, computeUnallocated(lib), body.resources);
        if (reason) return sendJson(res,409,{error:'logical_library_conflict',detail:reason});
        const created = {
          id,
          name: body.name,
          revision: 1,
          resources: {
            drives: Array.isArray(body.resources?.drives) ? body.resources.drives : [],
            storage_slots: Array.isArray(body.resources?.storage_slots)
              ? body.resources.storage_slots
              : [],
          },
          created_at_ms: nowMs(),
          updated_at_ms: nowMs(),
        };
        lib.logicalLibraries.push(created);
        lib.logical_partitioning_enabled = true;
        const receipt = { logical_library: structuredClone(created), library_serial: serial, namespace: lib.namespace };
        lib.logicalRequests[id] = { method, fingerprint, receipt };
        return sendJson(res, 200, receipt);
      }
    }

    const llActivationMatch = sub.match(/^\/logical-libraries\/activation\/([^/]+)$/);
    if (method === 'GET' && llActivationMatch) {
      const op = llActivationMatch[1];
      const rec = lib.logicalChanges[op] || {
        operation: op,
        status: 'succeeded',
        phase: 'active',
        updated_at_ms: nowMs(),
      };
      return sendJson(res, 200, rec);
    }

    const llChangeMatch = sub.match(/^\/logical-libraries\/([^/]+)\/changes\/([^/]+)$/);
    if (method === 'GET' && llChangeMatch) {
      const op = llChangeMatch[2];
      const rec = lib.logicalChanges[op];
      if (!rec || rec.id !== decodeURIComponent(llChangeMatch[1])) return sendJson(res, 404, { error: '逻辑带库变更回执不存在' });
      return sendJson(res, 200, rec);
    }

    const llItemMatch = sub.match(/^\/logical-libraries\/([^/]+)$/);
    if (llItemMatch) {
      const sel = decodeURIComponent(llItemMatch[1]);
      const idx = lib.logicalLibraries.findIndex((x) => x.id === sel || x.name === sel);
      const ll = lib.logicalLibraries[idx];
      if (method === 'GET') {
        if (!ll) return sendJson(res, 404, { error: 'logical_library_not_found' });
        return sendJson(res, 200, {
          logical_library: ll,
          library_serial: serial,
          namespace: lib.namespace,
          observations: { observed_at: lib.inventory_collected_at, reconciled: true },
        });
      }
      if (method !== 'PATCH' && method !== 'DELETE')
        return sendJson(res, 405, { error: 'method_not_allowed' });
      const body = await readBody(req);
      const fingerprint = JSON.stringify({ target: sel, body });
      const saved = lib.logicalRequests[body.operation];
      if (saved) return saved.method === method && saved.fingerprint === fingerprint
        ? sendJson(res, 200, saved.receipt)
        : sendJson(res, 409, { error: 'logical_library_conflict' });
      if (!ll) return sendJson(res, 404, { error: 'logical_library_not_found' });
      if (lib.logicalLibraries[idx] !== ll || body.revision !== ll.revision)
        return sendJson(res, 409, { error: 'revision_conflict', detail: '逻辑带库版本已变化，请刷新后重新确认' });
      if (method === 'PATCH') {
        const rep = body.replacement || body;
        if (rep.resources && topology) {
          const reason = topology.validateAllocation(lib, computeUnallocated(lib), {...ll.resources, ...rep.resources}, ll.resources);
          if (reason) return sendJson(res,409,{error:'logical_library_conflict',detail:reason});
        }
        ll.name = rep.name ?? ll.name;
        if (rep.resources) {
          ll.resources = {
            ie_slots: ll.resources.ie_slots ?? [],
            drives: Array.isArray(rep.resources.drives)
              ? rep.resources.drives
              : ll.resources.drives,
            storage_slots: Array.isArray(rep.resources.storage_slots)
              ? rep.resources.storage_slots
              : ll.resources.storage_slots,
          };
        }
        ll.revision += 1;
        ll.updated_at_ms = nowMs();
        const op = body.operation || crypto.randomUUID();
        const receipt = {
          operation: op,
          library_serial: serial,
          namespace: lib.namespace,
          id: ll.id,
          status: 'succeeded',
          deleted: false,
          revision: ll.revision,
          logical_library: structuredClone(ll),
        };
        lib.logicalChanges[op] = receipt;
        lib.logicalRequests[op] = { method, fingerprint, receipt };
        return sendJson(res, 200, receipt);
      }
      if (method === 'DELETE') {
        const hasPools = lib.pools.some((p) => p.logical_library === ll.id) ||
          lib.tapes.some(t=>t.logical_library_id===ll.id&&t.media_group);
        if (hasPools) {
          return sendJson(res, 409, {
            error: 'logical_library_has_pools',
            detail: '该逻辑带库下仍有普通磁带池，请先处理后再删除',
          });
        }
        lib.logicalLibraries.splice(idx, 1);
        // Removing the last logical library does not disable partitioning.
        const op = body.operation || crypto.randomUUID();
        const receipt = { operation: op, library_serial: serial, namespace: lib.namespace, id: ll.id, status: 'succeeded', deleted: true, logical_library: { ...structuredClone(ll), revision: ll.revision + 1 } };
        lib.logicalChanges[op] = receipt;
        lib.logicalRequests[op] = { method, fingerprint, receipt };
        return sendJson(res, 200, receipt);
      }
    }

    // Drives & Policy
    if (method === 'GET' && sub === '/drives') {
      return sendJson(res, 200, {
        version: 1,
        library_serial: serial,
        namespace: lib.namespace,
        inventory_observation: { observed_at: lib.inventory_collected_at },
        drives: lib.drives,
        items: lib.drives,
      });
    }
    const driveMatch = sub.match(/^\/drives\/([^/]+)$/);
    if (method === 'GET' && driveMatch) {
      const target = decodeURIComponent(driveMatch[1]);
      const drv = lib.drives.find((d) => d.serial === target);
      if (!drv) return sendJson(res, 404, { error: '驱动器不存在' });
      return sendJson(res, 200, {
        version: 1,
        library_serial: serial,
        namespace: lib.namespace,
        item: drv,
        ...drv,
      });
    }
    if (method === 'GET' && sub === '/policy') {
      const kind = urlObj.searchParams.get('kind');
      const targetRaw = urlObj.searchParams.get('target') || '';
      const target = b64UrlDecode(targetRaw);
      if (kind === 'drive') {
        const policy = lib.drivePolicies[target] || { revision: 0, enabled: true, role: 'mrg' };
        return sendJson(res, 200, {
          library_serial: serial,
          namespace: lib.namespace,
          kind: 'drive',
          target,
          policy,
          ...policy,
        });
      }
      if (kind === 'tape') {
        const tape = lib.tapes.find((t) => t.barcode === target);
        const policy = tape?.policy || { revision: 0, online: true, blacklisted: false };
        return sendJson(res, 200, {
          library_serial: serial,
          namespace: lib.namespace,
          kind: 'tape',
          target,
          policy,
          ...policy,
        });
      }
      return sendJson(res, 404, { error: '策略不存在' });
    }

    // Pools
    if (method === 'POST' && sub === '/pool-create/preview') {
      const body = await readBody(req);
      const barcodes = Array.isArray(body.tapes) ? body.tapes : [];
      const tapeResults = barcodes.map((b) => {
        const found = lib.tapes.find((t) => t.barcode === b);
        if (!found) {
          return { barcode: b, status: 'blocked', eligible: false, reason: '当前带库未找到该条码' };
        }
        if (found.purpose === 'cleaning') {
          return { barcode: b, status: 'blocked', eligible: false, reason: '清洗带不可加入普通磁带池' };
        }
        if (found.media_group || found.pool_id || found.assignment?.pool) {
          return { barcode: b, status: 'blocked', eligible: false, reason: '该磁带已归属其他磁带池' };
        }
        return {
          barcode: b,
          status: 'eligible',
          eligible: true,
          format_required: true,
          detail: '未分池数据带，满足建池条件',
        };
      });
      const allEligible = tapeResults.every((t) => t.status === 'eligible');
      return sendJson(res, 200, {
        version: 1,
        library_serial: serial,
        namespace: lib.namespace,
        status: allEligible ? 'eligible' : 'blocked',
        name: body.name,
        name_available: !lib.pools.some((p) => p.name === body.name),
        file_limit: body.file_limit || 200000,
        inventory_observed_at: lib.inventory_collected_at,
        tapes: tapeResults,
        detail: allEligible
          ? `预检通过：共 ${barcodes.length} 盘磁带可用于建池`
          : '部分所选磁带不满足建池条件，请核对原因',
      });
    }

    const poolCreateMatch = sub.match(/^\/pool-create\/([^/]+)$/);
    if (method === 'GET' && poolCreateMatch) {
      const id = poolCreateMatch[1];
      const rec = lib.poolCreates[id];
      if (!rec) return sendJson(res, 404, { error: '建池任务不存在' });
      return sendJson(res, 200, rec);
    }

    if (sub === '/pools') {
      const llHeader = req.headers['x-tapers-logical-library'];
      if (method === 'GET') {
        const filtered = llHeader
          ? lib.pools.filter((p) => p.logical_library === llHeader)
          : lib.pools;
        return sendJson(res, 200, {
          version: 1,
          library_serial: serial,
          namespace: lib.namespace,
          pools: filtered,
          items: filtered,
          next: null,
        });
      }
      if (method === 'POST') {
        const body = await readBody(req);
        const id = body.id || crypto.randomUUID();
        const llId = llHeader || body.logical_library || null;
        const llObj = llId ? lib.logicalLibraries.find((x) => x.id === llId) : null;
        if (topology && (lib.logical_partitioning_enabled || lib.logicalLibraries.length) &&
            (!llObj || body.tapes?.some(barcode => topology.scopeBlock(lib, {barcode}) ||
              !lib.tapes.some(t=>t.barcode===barcode && t.logical_library_id===llObj.id))))
          return sendJson(res,409,{error:'logical_scope_required',detail:'请使用同一逻辑带库的资源'});
        const pool = {
          id,
          library_serial: serial,
          name: body.name,
          logical_library: llId,
          logical_library_id: llId,
          logical_library_name: llObj ? llObj.name : null,
          file_limit: body.file_limit || 200000,
          revision: 1,
          policy: { ...DEFAULT_POOL_POLICY, ...(body.policy || {}) },
          created_at_millis: nowMs(),
          created_at: nowIso(),
          updated_at_ms: nowMs(),
        };
        if (Array.isArray(body.tapes) && body.tapes.length > 0) {
          const rec = {
            version: 1,
            library_serial: serial,
            namespace: lib.namespace,
            logical_library: llId,
            id,
            name: body.name,
            file_limit: pool.file_limit,
            status: 'running',
            confirm_format: Boolean(body.confirm_format),
            tapes: body.tapes.map((b) => ({ barcode: b, status: 'running' })),
            pool: null,
            updated_at_ms: nowMs(),
          };
          lib.poolCreates[id] = rec;
          setTimeout(() => {
            lib.pools.push(pool);
            for (const b of body.tapes) {
              const t = lib.tapes.find((x) => x.barcode === b);
              if (t) {
                t.pool_id = id;
                t.pool_name = pool.name;
                t.logical_library_id = llId;
                t.logical_library_name = llObj ? llObj.name : null;
                t.assignment = {
                  library: serial,
                  namespace: lib.namespace,
                  pool: id,
                  barcode: b,
                  volume: crypto.randomUUID(),
                  revision: 1,
                  online: true,
                  blacklisted: false,
                };
                t.status = 'online';
                t.online = true;
              }
            }
            rec.status = 'succeeded';
            rec.tapes = body.tapes.map((b) => ({ barcode: b, status: 'succeeded' }));
            rec.pool = pool;
            rec.updated_at_ms = nowMs();
          }, 2500);
          return sendJson(res, 202, rec);
        }
        lib.pools.push(pool);
        return sendJson(res, 200, {
          library_serial: serial,
          namespace: lib.namespace,
          created: true,
          pool,
          ...pool,
        });
      }
    }

    // Pool tapes & pool tape lifecycle
    const poolTapeActionMatch = sub.match(
      /^\/pools\/([^/]+)\/tapes\/([^/]+)\/(move|assign|unassign|import|online|offline|set|validate|reclaim)$/,
    );
    if (method === 'POST' && poolTapeActionMatch) {
      const body = await readBody(req);
      return handleAdmitTask(lib, body, res);
    }

    const poolTapeItemMatch = sub.match(/^\/pools\/([^/]+)\/tapes\/([^/]+)$/);
    if (method === 'GET' && poolTapeItemMatch) {
      const [, poolId, barcode] = poolTapeItemMatch;
      const tape = lib.tapes.find(
        (t) =>
          t.barcode === decodeURIComponent(barcode) &&
          (t.pool_id === poolId || t.assignment?.pool === poolId),
      );
      if (!tape) return sendJson(res, 404, { error: '池内磁带不存在' });
      return sendJson(res, 200, {
        version: 1,
        library_serial: serial,
        namespace: lib.namespace,
        tape,
        ...tape,
      });
    }

    const poolTapesMatch = sub.match(/^\/pools\/([^/]+)\/tapes$/);
    if (method === 'GET' && poolTapesMatch) {
      const poolId = decodeURIComponent(poolTapesMatch[1]);
      const tapes = lib.tapes.filter((t) => t.pool_id === poolId || t.assignment?.pool === poolId);
      return sendJson(res, 200, {
        version: 1,
        library_serial: serial,
        namespace: lib.namespace,
        pool: poolId,
        pool_id: poolId,
        tapes,
        items: tapes,
        next: null,
      });
    }

    const poolItemMatch = sub.match(/^\/pools\/([^/]+)$/);
    if (poolItemMatch) {
      const sel = decodeURIComponent(poolItemMatch[1]);
      const pool = lib.pools.find((p) => p.id === sel || p.name === sel);
      if (!pool) return sendJson(res, 404, { error: '磁带池不存在' });
      if (method === 'GET') {
        const tapeCount = lib.tapes.filter(
          (t) => t.pool_id === pool.id || t.assignment?.pool === pool.id,
        ).length;
        return sendJson(res, 200, {
          library_serial: serial,
          namespace: lib.namespace,
          pool: { ...pool, tape_count: tapeCount },
          ...pool,
          tape_count: tapeCount,
        });
      }
      if (method === 'PATCH' || method === 'DELETE') {
        const body = await readBody(req);
        return handleAdmitTask(lib, body, res);
      }
    }

    // Library tapes & unassigned tape actions
    const tapeActionMatch = sub.match(/^\/tapes\/([^/]+)\/(move|assign|import)$/);
    if (method === 'POST' && tapeActionMatch) {
      const body = await readBody(req);
      return handleAdmitTask(lib, body, res);
    }

    if (method === 'GET' && sub === '/tapes') {
      const llHeader = req.headers['x-tapers-logical-library'];
      const poolParam = urlObj.searchParams.get('pool');
      let items = lib.tapes;
      if (llHeader) {
        items = items.filter((t) => t.logical_library_id === llHeader);
      }
      if (poolParam) {
        items = items.filter((t) => t.pool_id === poolParam || t.assignment?.pool === poolParam);
      }
      return sendJson(res, 200, {
        version: 1,
        library_serial: serial,
        namespace: lib.namespace,
        inventory_available: lib.inventory_state !== 'uncollected',
        tapes: items,
        items,
        next: null,
      });
    }

    const tapeItemMatch = sub.match(/^\/tapes\/([^/]+)$/);
    if (method === 'GET' && tapeItemMatch) {
      const barcode = decodeURIComponent(tapeItemMatch[1]);
      const tape = lib.tapes.find((t) => t.barcode === barcode);
      if (!tape) return sendJson(res, 404, { error: '磁带不存在' });
      return sendJson(res, 200, {
        version: 1,
        library_serial: serial,
        namespace: lib.namespace,
        tape,
        ...tape,
      });
    }

    // Tasks & Unified Requests
    if (method === 'GET' && sub === '/tasks') {
      return sendJson(res, 200, {
        library_serial: serial,
        namespace: lib.namespace,
        tasks: lib.tasks,
        items: lib.tasks,
        next: null,
      });
    }

    const taskCancelMatch = sub.match(/^\/tasks\/(\d+)\/([^/]+)\/cancel$/);
    if (method === 'POST' && taskCancelMatch) {
      const epoch = Number(taskCancelMatch[1]);
      const op = taskCancelMatch[2];
      const task = lib.tasks.find((t) => t.epoch === epoch && t.operation === op);
      if (!task) return sendJson(res, 404, { error: '管理任务不存在' });
      if (task.status === 'queued') {
        task.status = 'cancelled';
        task.stage = '已取消';
        task.completed_at_millis = nowMs();
        task.result = { cancelled: true };
        return sendJson(res, 200, task);
      }
      return sendJson(res, 409, {
        error: 'task_not_cancellable',
        detail: `当前状态 ${task.status} 不可取消`,
      });
    }

    const taskItemMatch = sub.match(/^\/tasks\/(\d+)\/([^/]+)$/);
    if (method === 'GET' && taskItemMatch) {
      const epoch = Number(taskItemMatch[1]);
      const op = taskItemMatch[2];
      const task = lib.tasks.find((t) => t.epoch === epoch && t.operation === op);
      if (!task) return sendJson(res, 404, { error: '管理任务不存在' });
      return sendJson(res, 200, task);
    }

    if (method === 'POST' && sub === '/requests/prepare') {
      const body = await readBody(req);
      return sendJson(res, 200, { library_serial: serial, namespace: lib.namespace, request: body });
    }

    if (preview && method === 'POST' && sub === '/mock-topology') {
      const body=await readBody(req);
      if(body.library!==lib.library_serial||body.namespace!==lib.namespace||body.epoch!==lib.epoch)
        return sendJson(res,409,{error:'带库范围已变化'});
      return handleAdmitTask(lib,body,res);
    }
    if (method === 'POST' && sub === '/requests') {
      const body = await readBody(req);
      return handleAdmitTask(lib, body, res);
    }

    return sendJson(res, 404, { error: 'not_found', detail: `未匹配的带库接口: ${method} ${sub}` });
  } catch (err) {
    return sendJson(res, 400, {
      error: 'bad_request',
      detail: err instanceof Error ? err.message : String(err),
    });
  }
});

server.listen(PORT, HOST, () => {
  console.log(`[mock-ltfsd] listening on http://${HOST}:${server.address().port}`);
});
