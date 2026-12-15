#!/usr/bin/env node
/**
 * Stateful in-memory Mock ltfsd server for Tape Vault Management Console UI preview.
 * Zero external dependencies (Node 22 built-in http/crypto). Not for production use.
 */
import http from 'node:http';
import crypto from 'node:crypto';

const PORT = Number(process.env.MOCK_LTFSD_PORT || 17400);
const HOST = process.env.MOCK_LTFSD_HOST || '0.0.0.0';

const NS_1 = '11111111-1111-4111-8111-111111111111';
const NS_2 = '22222222-2222-4222-8222-222222222222';
const LL_ARCHIVE = 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1';
const LL_STAGING = 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa2';
const POOL_COLD = 'bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb1';
const POOL_HOT = 'bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb2';
const POOL_SCRATCH = 'bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb3';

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

const state = {
  libraries: {
    'IBM-TS4300-001': {
      changer_serial: 'IBM-TS4300-001',
      namespace: NS_1,
      epoch: 3,
      model: 'IBM 3555-L3A TS4300',
      drive_serials: ['DRV-LTO9-001', 'DRV-LTO9-002', 'DRV-LTO9-003', 'DRV-LTO9-004'],
      all_storage_slots: [1001, 1002, 1003, 1004, 1005, 1006, 1007, 1008, 1009, 1010, 1011, 1012],
      all_ie_slots: [16, 17, 18, 19],
      handoff: null,
      handoffs: {},
      logicalLibraries: [
        {
          id: LL_ARCHIVE,
          name: 'll-archive',
          revision: 2,
          resources: {
            drives: ['DRV-LTO9-001', 'DRV-LTO9-002'],
            storage_slots: [1001, 1002, 1003, 1004, 1005],
            ie_slots: [16, 17],
          },
          created_at_ms: nowMs() - 86400_000 * 10,
          updated_at_ms: nowMs() - 3600_000 * 5,
        },
        {
          id: LL_STAGING,
          name: 'll-staging',
          revision: 1,
          resources: {
            drives: ['DRV-LTO9-003'],
            storage_slots: [1006, 1007, 1008],
            ie_slots: [18],
          },
          created_at_ms: nowMs() - 86400_000 * 6,
          updated_at_ms: nowMs() - 86400_000 * 2,
        },
      ],
      logicalChanges: {},
      drives: [
        { serial: 'DRV-LTO9-001', owner: 1, owner_epoch: 12, state: 'ready', volume: 'L90001L9', recall: null },
        { serial: 'DRV-LTO9-002', owner: 2, owner_epoch: 12, state: 'idle', volume: null, recall: null },
        { serial: 'DRV-LTO9-003', owner: 1, owner_epoch: 12, state: 'ready', volume: 'L90004L9', recall: null },
        { serial: 'DRV-LTO9-004', owner: 3, owner_epoch: 12, state: 'idle', volume: null, recall: null },
      ],
      drivePolicies: {
        'DRV-LTO9-001': { revision: 2, enabled: true, role: 'mrg' },
        'DRV-LTO9-002': { revision: 1, enabled: true, role: 'mr' },
        'DRV-LTO9-003': { revision: 1, enabled: true, role: 'g' },
        'DRV-LTO9-004': { revision: 0, enabled: false, role: 'r' },
      },
      nodes: [
        { id: 1, name: 'ltfs-node-01', role: 'Leader', state: 'ready', endpoint: '10.131.6.187:7401', drives: ['DRV-LTO9-001', 'DRV-LTO9-003'] },
        { id: 2, name: 'ltfs-node-02', role: 'Follower', state: 'ready', endpoint: '10.131.6.188:7401', drives: ['DRV-LTO9-002'] },
        { id: 3, name: 'ltfs-node-03', role: 'Follower', state: 'ready', endpoint: '10.131.6.189:7401', drives: ['DRV-LTO9-004'] },
      ],
      pools: [
        {
          id: POOL_COLD,
          name: 'cold-archive-01',
          logical_library: LL_ARCHIVE,
          file_limit: 200000,
          revision: 3,
          policy: { media_restriction: 'L9', reclaim_threshold_percent: 30 },
          created_at_ms: nowMs() - 86400_000 * 9,
          updated_at_ms: nowMs() - 3600_000 * 3,
        },
        {
          id: POOL_HOT,
          name: 'staging-ingest-01',
          logical_library: LL_STAGING,
          file_limit: 100000,
          revision: 1,
          policy: { media_restriction: 'L9' },
          created_at_ms: nowMs() - 86400_000 * 5,
          updated_at_ms: nowMs() - 86400_000,
        },
        {
          id: POOL_SCRATCH,
          name: 'empty-scratch',
          logical_library: null,
          file_limit: 50000,
          revision: 1,
          policy: {},
          created_at_ms: nowMs() - 86400_000 * 2,
          updated_at_ms: nowMs() - 86400_000 * 2,
        },
      ],
      poolCreates: {},
      tapes: [
        {
          barcode: 'L90001L9',
          status: 'online',
          location: { kind: 'drive', address: 256, drive_serial: 'DRV-LTO9-001' },
          assignment: { pool: POOL_COLD, volume: '99999999-1111-4111-8111-000000000001', revision: 4 },
          capacity: { total_bytes: 18_000_000_000_000, used_bytes: 6_400_000_000_000, remaining_bytes: 11_600_000_000_000 },
          policy: { revision: 1, online: true, blacklisted: false },
        },
        {
          barcode: 'L90002L9',
          status: 'online',
          location: { kind: 'homeslot', address: 1001 },
          assignment: { pool: POOL_COLD, volume: '99999999-1111-4111-8111-000000000002', revision: 2 },
          capacity: { total_bytes: 18_000_000_000_000, used_bytes: 14_200_000_000_000, remaining_bytes: 3_800_000_000_000 },
          policy: { revision: 1, online: true, blacklisted: false },
        },
        {
          barcode: 'L90003L9',
          status: 'offline',
          location: { kind: 'homeslot', address: 1002 },
          assignment: { pool: POOL_COLD, volume: '99999999-1111-4111-8111-000000000003', revision: 3 },
          capacity: { total_bytes: 18_000_000_000_000, used_bytes: 17_100_000_000_000, remaining_bytes: 900_000_000_000 },
          policy: { revision: 2, online: false, blacklisted: false, offline_message: '计划维护离线' },
        },
        {
          barcode: 'L90004L9',
          status: 'online',
          location: { kind: 'drive', address: 258, drive_serial: 'DRV-LTO9-003' },
          assignment: { pool: POOL_HOT, volume: '99999999-1111-4111-8111-000000000004', revision: 1 },
          capacity: { total_bytes: 18_000_000_000_000, used_bytes: 2_100_000_000_000, remaining_bytes: 15_900_000_000_000 },
          policy: { revision: 1, online: true, blacklisted: false },
        },
        {
          barcode: 'L90005L9',
          status: 'blacklisted',
          location: { kind: 'homeslot', address: 1006 },
          assignment: { pool: POOL_HOT, volume: '99999999-1111-4111-8111-000000000005', revision: 2 },
          capacity: { total_bytes: 18_000_000_000_000, used_bytes: 900_000_000_000, remaining_bytes: 17_100_000_000_000 },
          policy: { revision: 3, online: false, blacklisted: true, offline_message: '磁道校验告警隔离' },
        },
        {
          barcode: 'L90006L9',
          status: 'unassigned',
          location: { kind: 'homeslot', address: 1009 },
          assignment: null,
          capacity: { total_bytes: 18_000_000_000_000, used_bytes: 0, remaining_bytes: 18_000_000_000_000 },
          policy: { revision: 0, online: true, blacklisted: false },
        },
        {
          barcode: 'L90007L9',
          status: 'unassigned',
          location: { kind: 'homeslot', address: 1010 },
          assignment: null,
          capacity: { total_bytes: 18_000_000_000_000, used_bytes: 0, remaining_bytes: 18_000_000_000_000 },
          policy: { revision: 0, online: true, blacklisted: false },
        },
        {
          barcode: 'L90008L9',
          status: 'unassigned',
          location: { kind: 'ieslot', address: 19 },
          assignment: null,
          capacity: { total_bytes: 18_000_000_000_000, used_bytes: 0, remaining_bytes: 18_000_000_000_000 },
          policy: { revision: 0, online: true, blacklisted: false },
        },
      ],
      tasks: [
        {
          library: 'IBM-TS4300-001',
          namespace: NS_1,
          epoch: 3,
          operation: 'cccccccc-cccc-4ccc-8ccc-000000000001',
          kind: 'library-rescan',
          status: 'succeeded',
          created_at_ms: nowMs() - 600_000,
          updated_at_ms: nowMs() - 585_000,
          receipt: { scanned_slots: 12, scanned_drives: 4, observed_tapes: 8 },
        },
        {
          library: 'IBM-TS4300-001',
          namespace: NS_1,
          epoch: 3,
          operation: 'cccccccc-cccc-4ccc-8ccc-000000000002',
          kind: 'media-validate',
          status: 'succeeded',
          created_at_ms: nowMs() - 300_000,
          updated_at_ms: nowMs() - 270_000,
          change: { kind: 'media-validate', barcode: 'L90001L9', pool: POOL_COLD },
          receipt: { barcode: 'L90001L9', label_ok: true, index_ok: true },
        },
      ],
    },
    'IBM-TS4300-002': {
      changer_serial: 'IBM-TS4300-002',
      namespace: NS_2,
      epoch: 1,
      model: 'IBM 3555-L3A TS4300 (Backup)',
      drive_serials: ['DRV-BKP-001', 'DRV-BKP-002'],
      all_storage_slots: [2001, 2002, 2003, 2004],
      all_ie_slots: [32, 33],
      handoff: null,
      handoffs: {},
      logicalLibraries: [],
      logicalChanges: {},
      drives: [
        { serial: 'DRV-BKP-001', owner: 1, owner_epoch: 5, state: 'idle', volume: null, recall: null },
        { serial: 'DRV-BKP-002', owner: 2, owner_epoch: 5, state: 'idle', volume: null, recall: null },
      ],
      drivePolicies: {
        'DRV-BKP-001': { revision: 0, enabled: true, role: 'mrg' },
        'DRV-BKP-002': { revision: 0, enabled: true, role: 'mrg' },
      },
      nodes: [
        { id: 1, name: 'ltfs-node-01', role: 'Leader', state: 'ready', endpoint: '10.131.6.187:7401', drives: ['DRV-BKP-001'] },
        { id: 2, name: 'ltfs-node-02', role: 'Follower', state: 'ready', endpoint: '10.131.6.188:7401', drives: ['DRV-BKP-002'] },
      ],
      pools: [],
      poolCreates: {},
      tapes: [
        {
          barcode: 'B90001L9',
          status: 'unassigned',
          location: { kind: 'homeslot', address: 2001 },
          assignment: null,
          capacity: { total_bytes: 18_000_000_000_000, used_bytes: 0, remaining_bytes: 18_000_000_000_000 },
          policy: { revision: 0, online: true, blacklisted: false },
        },
      ],
      tasks: [],
    },
  },
};

function computeUnallocated(lib) {
  const usedDrives = new Set();
  const usedStorage = new Set();
  const usedIe = new Set();
  for (const ll of lib.logicalLibraries) {
    ll.resources.drives.forEach((d) => usedDrives.add(d));
    ll.resources.storage_slots.forEach((s) => usedStorage.add(s));
    ll.resources.ie_slots.forEach((s) => usedIe.add(s));
  }
  return {
    drives: lib.drive_serials.filter((d) => !usedDrives.has(d)),
    storage_slots: lib.all_storage_slots.filter((s) => !usedStorage.has(s)),
    ie_slots: lib.all_ie_slots.filter((s) => !usedIe.has(s)),
  };
}

function scheduleTaskProgress(lib, task, onComplete) {
  setTimeout(() => {
    if (task.status === 'queued') {
      task.status = 'running';
      task.updated_at_ms = nowMs();
    }
  }, 1200);
  setTimeout(() => {
    if (task.status === 'queued' || task.status === 'running') {
      try {
        const receipt = onComplete ? onComplete() : { ok: true };
        task.status = 'succeeded';
        task.receipt = receipt;
        task.updated_at_ms = nowMs();
      } catch (err) {
        task.status = 'failed';
        task.error = err instanceof Error ? err.message : String(err);
        task.updated_at_ms = nowMs();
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

function handleAdmitTask(lib, envelope, res) {
  const op = envelope.operation || crypto.randomUUID();
  const existing = lib.tasks.find((t) => t.operation === op && t.epoch === envelope.epoch);
  if (existing) {
    return sendJson(res, existing.status === 'queued' ? 202 : 200, existing);
  }
  const change = envelope.change || {};
  const kind = change.kind || 'library-rescan';
  const task = {
    library: lib.changer_serial,
    namespace: lib.namespace,
    epoch: envelope.epoch ?? lib.epoch,
    operation: op,
    kind,
    status: 'queued',
    change,
    created_at_ms: nowMs(),
    updated_at_ms: nowMs(),
  };
  lib.tasks.unshift(task);

  scheduleTaskProgress(lib, task, () => {
    if (kind === 'drive' && change.serial) {
      const prev = lib.drivePolicies[change.serial] || { revision: 0, enabled: true, role: 'mrg' };
      const patch = change.patch || {};
      lib.drivePolicies[change.serial] = {
        revision: prev.revision + 1,
        enabled: typeof patch.enabled === 'boolean' ? patch.enabled : prev.enabled,
        role: typeof patch.role === 'string' ? patch.role : prev.role,
      };
      return { serial: change.serial, policy: lib.drivePolicies[change.serial] };
    }
    if (kind === 'pool' && change.pool) {
      const pool = lib.pools.find((p) => p.id === change.pool);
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
    if (kind === 'pool-delete' && change.pool) {
      const idx = lib.pools.findIndex((p) => p.id === change.pool);
      const hasTapes = lib.tapes.some((t) => t.assignment?.pool === change.pool);
      if (hasTapes) throw new Error('存储池仍有归属磁带，禁止删除');
      if (idx >= 0) lib.pools.splice(idx, 1);
      return { deleted_pool: change.pool };
    }
    if (kind === 'media-move' && change.barcode) {
      const tape = lib.tapes.find((t) => t.barcode === change.barcode);
      if (tape) {
        const dest = change.destination || 'homeslot';
        tape.location = { kind: dest, address: dest === 'ieslot' ? lib.all_ie_slots[0] : lib.all_storage_slots[0] };
      }
      return { barcode: change.barcode, destination: change.destination };
    }
    if (kind === 'media-assign' && change.barcode && change.pool) {
      const tape = lib.tapes.find((t) => t.barcode === change.barcode);
      if (tape) {
        tape.assignment = {
          pool: change.pool,
          volume: tape.assignment?.volume || crypto.randomUUID(),
          revision: (tape.assignment?.revision || 0) + 1,
        };
        tape.status = 'online';
      }
      return { barcode: change.barcode, pool: change.pool };
    }
    if (kind === 'media-unassign' && change.barcode) {
      const tape = lib.tapes.find((t) => t.barcode === change.barcode);
      if (tape) {
        tape.assignment = null;
        tape.status = 'unassigned';
      }
      return { barcode: change.barcode, unassigned: true };
    }
    if (kind === 'media-online' && change.barcode) {
      const tape = lib.tapes.find((t) => t.barcode === change.barcode);
      if (tape) {
        tape.status = 'online';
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
        if (patch.blacklisted === true) tape.status = 'blacklisted';
        else if (patch.online === false) tape.status = 'offline';
        else if (patch.online === true) tape.status = 'online';
      }
      return { barcode: change.barcode, policy: tape?.policy };
    }
    if (kind === 'media-reclaim' && change.barcode) {
      const tape = lib.tapes.find((t) => t.barcode === change.barcode);
      if (tape) {
        tape.capacity.used_bytes = 0;
        tape.capacity.remaining_bytes = tape.capacity.total_bytes;
      }
      return { barcode: change.barcode, reclaimed: true };
    }
    return { kind, completed_at: nowIso() };
  });

  return sendJson(res, 202, task);
}

const server = http.createServer(async (req, res) => {
  const urlObj = new URL(req.url || '/', `http://${req.headers.host || 'localhost'}`);
  const pathname = urlObj.pathname;
  const method = req.method || 'GET';

  try {
    if (method === 'GET' && pathname === '/readyz') {
      return sendJson(res, 200, { ready: true, mode: 'fdb_writer_mock', business_ready: true });
    }

    if (method === 'GET' && pathname === '/cluster') {
      const libraries = Object.values(state.libraries).map((lib) => ({
        changer_serial: lib.changer_serial,
        drive_serials: lib.drive_serials,
        applied_index: 128,
        leader: 1,
        role: 'Leader',
        term: 5,
      }));
      return sendJson(res, 200, {
        id: 1,
        role: 'Leader',
        leader: 1,
        term: 5,
        applied_index: 128,
        default_library: 'IBM-TS4300-001',
        gateway: { executor: { node: 1, round: 5, fenced: false }, executor_ready: true },
        vips: [{ address: '10.131.6.187', token: 'vip-primary', holder: { node: 1, round: 5 } }],
        libraries,
      });
    }

    if (method === 'GET' && pathname === '/admin/libraries') {
      const items = Object.values(state.libraries).map((lib) => ({
        changer_serial: lib.changer_serial,
        serial: lib.changer_serial,
        model: lib.model,
        namespace: lib.namespace,
        epoch: lib.epoch,
        drive_count: lib.drive_serials.length,
        drive_serials: lib.drive_serials,
        tape_count: lib.tapes.length,
        pool_count: lib.pools.length,
        logical_library_count: lib.logicalLibraries.length,
        handoff: lib.handoff,
      }));
      return sendJson(res, 200, { libraries: items, items });
    }

    if (method === 'GET' && pathname === '/admin/tapes') {
      const items = Object.values(state.libraries).flatMap((lib) =>
        lib.tapes.map((t) => ({ ...t, library_serial: lib.changer_serial })),
      );
      return sendJson(res, 200, { tapes: items, items });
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
        library_serial: serial,
        namespace: lib.namespace,
        epoch: lib.epoch,
        accepting_epoch: lib.epoch,
        window: { accepting: lib.epoch },
      });
    }

    if (method === 'GET' && sub === '/library') {
      return sendJson(res, 200, {
        changer_serial: serial,
        serial,
        model: lib.model,
        namespace: lib.namespace,
        epoch: lib.epoch,
        drive_serials: lib.drive_serials,
        drive_count: lib.drive_serials.length,
        storage_slot_count: lib.all_storage_slots.length,
        ie_slot_count: lib.all_ie_slots.length,
        tape_count: lib.tapes.length,
        pool_count: lib.pools.length,
        handoff: lib.handoff,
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
        if (!rec) return sendJson(res, 404, { error: '带库交还或加载请求不存在' });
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
          rec.phase = isRelease ? 'released' : 'acquired';
          rec.updated_at_ms = nowMs();
        }, 2500);
        return sendJson(res, 202, rec);
      }
    }

    // Logical Libraries
    if (sub === '/logical-libraries') {
      if (method === 'GET') {
        return sendJson(res, 200, {
          library_serial: serial,
          namespace: lib.namespace,
          logical_libraries: lib.logicalLibraries,
          items: lib.logicalLibraries,
          unallocated: computeUnallocated(lib),
        });
      }
      if (method === 'POST') {
        const body = await readBody(req);
        const id = body.id || crypto.randomUUID();
        const created = {
          id,
          name: body.name,
          revision: 1,
          resources: body.resources || { drives: [], storage_slots: [], ie_slots: [] },
          created_at_ms: nowMs(),
          updated_at_ms: nowMs(),
        };
        lib.logicalLibraries.push(created);
        return sendJson(res, 200, { logical_library: created, ...created });
      }
    }

    const llActivationMatch = sub.match(/^\/logical-libraries\/activation\/([^/]+)$/);
    if (method === 'GET' && llActivationMatch) {
      const op = llActivationMatch[1];
      const rec = lib.logicalChanges[op] || { operation: op, status: 'succeeded', phase: 'active', updated_at_ms: nowMs() };
      return sendJson(res, 200, rec);
    }

    const llChangeMatch = sub.match(/^\/logical-libraries\/([^/]+)\/changes\/([^/]+)$/);
    if (method === 'GET' && llChangeMatch) {
      const op = llChangeMatch[2];
      const rec = lib.logicalChanges[op];
      if (!rec) return sendJson(res, 404, { error: '逻辑带库变更回执不存在' });
      return sendJson(res, 200, rec);
    }

    const llItemMatch = sub.match(/^\/logical-libraries\/([^/]+)$/);
    if (llItemMatch) {
      const sel = decodeURIComponent(llItemMatch[1]);
      const idx = lib.logicalLibraries.findIndex((x) => x.id === sel || x.name === sel);
      if (idx < 0) return sendJson(res, 404, { error: '逻辑带库不存在' });
      const ll = lib.logicalLibraries[idx];
      if (method === 'GET') {
        return sendJson(res, 200, {
          ...ll,
          library_serial: serial,
          namespace: lib.namespace,
          observations: { observed_at_ms: nowMs(), owner: 1, round: 5, reconciled: true },
        });
      }
      if (method === 'PATCH') {
        const body = await readBody(req);
        const rep = body.replacement || body;
        ll.name = rep.name ?? ll.name;
        ll.resources = rep.resources ?? ll.resources;
        ll.revision += 1;
        ll.updated_at_ms = nowMs();
        const op = body.operation || crypto.randomUUID();
        const receipt = { operation: op, id: ll.id, status: 'succeeded', revision: ll.revision, logical_library: ll };
        lib.logicalChanges[op] = receipt;
        return sendJson(res, 200, receipt);
      }
      if (method === 'DELETE') {
        const body = await readBody(req);
        lib.logicalLibraries.splice(idx, 1);
        const op = body.operation || crypto.randomUUID();
        const receipt = { operation: op, id: ll.id, status: 'succeeded', deleted: true };
        lib.logicalChanges[op] = receipt;
        return sendJson(res, 200, receipt);
      }
    }

    // Drives, Nodes & Policy
    if (method === 'GET' && sub === '/drives') {
      return sendJson(res, 200, { library_serial: serial, namespace: lib.namespace, drives: lib.drives, items: lib.drives });
    }
    const driveMatch = sub.match(/^\/drives\/([^/]+)$/);
    if (method === 'GET' && driveMatch) {
      const target = decodeURIComponent(driveMatch[1]);
      const drv = lib.drives.find((d) => d.serial === target);
      if (!drv) return sendJson(res, 404, { error: '驱动器不存在' });
      return sendJson(res, 200, drv);
    }
    if (method === 'GET' && sub === '/nodes') {
      return sendJson(res, 200, { library_serial: serial, namespace: lib.namespace, nodes: lib.nodes, items: lib.nodes });
    }
    const nodeMatch = sub.match(/^\/nodes\/([^/]+)$/);
    if (method === 'GET' && nodeMatch) {
      const target = decodeURIComponent(nodeMatch[1]);
      const node = lib.nodes.find((n) => String(n.id) === target || n.name === target);
      if (!node) return sendJson(res, 404, { error: '节点不存在' });
      return sendJson(res, 200, node);
    }
    if (method === 'GET' && sub === '/policy') {
      const kind = urlObj.searchParams.get('kind');
      const targetRaw = urlObj.searchParams.get('target') || '';
      const target = b64UrlDecode(targetRaw);
      if (kind === 'drive') {
        const policy = lib.drivePolicies[target] || { revision: 0, enabled: true, role: 'mrg' };
        return sendJson(res, 200, { kind: 'drive', target, policy, ...policy });
      }
      if (kind === 'tape') {
        const tape = lib.tapes.find((t) => t.barcode === target);
        const policy = tape?.policy || { revision: 0, online: true, blacklisted: false };
        return sendJson(res, 200, { kind: 'tape', target, policy, ...policy });
      }
      return sendJson(res, 404, { error: '策略不存在' });
    }

    // Pools
    if (method === 'POST' && sub === '/pool-create/preview') {
      const body = await readBody(req);
      const barcodes = body.tapes || [];
      return sendJson(res, 200, {
        ok: true,
        name: body.name,
        tapes: barcodes.map((b) => ({ barcode: b, eligible: true, action: 'format_and_assign' })),
        summary: `预检通过：共 ${barcodes.length} 盘磁带可用于建池`,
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
        const pool = {
          id,
          name: body.name,
          logical_library: llHeader || body.logical_library || null,
          file_limit: body.file_limit || 200000,
          revision: 1,
          policy: body.policy || {},
          created_at_ms: nowMs(),
          updated_at_ms: nowMs(),
        };
        if (Array.isArray(body.tapes) && body.tapes.length > 0) {
          const rec = { id, name: body.name, status: 'running', tapes: body.tapes, updated_at_ms: nowMs() };
          lib.poolCreates[id] = rec;
          setTimeout(() => {
            lib.pools.push(pool);
            for (const b of body.tapes) {
              const t = lib.tapes.find((x) => x.barcode === b);
              if (t) {
                t.assignment = { pool: id, volume: crypto.randomUUID(), revision: 1 };
                t.status = 'online';
              }
            }
            rec.status = 'succeeded';
            rec.pool = pool;
            rec.updated_at_ms = nowMs();
          }, 2500);
          return sendJson(res, 202, rec);
        }
        lib.pools.push(pool);
        return sendJson(res, 200, { pool, ...pool });
      }
    }

    // Pool tapes & pool tape lifecycle
    const poolTapeActionMatch = sub.match(/^\/pools\/([^/]+)\/tapes\/([^/]+)\/(move|assign|unassign|import|online|offline|set|validate|reclaim)$/);
    if (method === 'POST' && poolTapeActionMatch) {
      const body = await readBody(req);
      return handleAdmitTask(lib, body, res);
    }

    const poolTapeItemMatch = sub.match(/^\/pools\/([^/]+)\/tapes\/([^/]+)$/);
    if (method === 'GET' && poolTapeItemMatch) {
      const [, poolId, barcode] = poolTapeItemMatch;
      const tape = lib.tapes.find((t) => t.barcode === decodeURIComponent(barcode) && t.assignment?.pool === poolId);
      if (!tape) return sendJson(res, 404, { error: '池内磁带不存在' });
      return sendJson(res, 200, tape);
    }

    const poolTapesMatch = sub.match(/^\/pools\/([^/]+)\/tapes$/);
    if (method === 'GET' && poolTapesMatch) {
      const poolId = decodeURIComponent(poolTapesMatch[1]);
      const tapes = lib.tapes.filter((t) => t.assignment?.pool === poolId);
      return sendJson(res, 200, { library_serial: serial, namespace: lib.namespace, pool_id: poolId, tapes, items: tapes, next: null });
    }

    const poolItemMatch = sub.match(/^\/pools\/([^/]+)$/);
    if (poolItemMatch) {
      const sel = decodeURIComponent(poolItemMatch[1]);
      const pool = lib.pools.find((p) => p.id === sel || p.name === sel);
      if (!pool) return sendJson(res, 404, { error: '存储池不存在' });
      if (method === 'GET') {
        const tapeCount = lib.tapes.filter((t) => t.assignment?.pool === pool.id).length;
        return sendJson(res, 200, { ...pool, tape_count: tapeCount, library_serial: serial, namespace: lib.namespace });
      }
      if (method === 'PATCH' || method === 'DELETE') {
        const body = await readBody(req);
        return handleAdmitTask(lib, body, res);
      }
    }

    // Library tapes & unassigned tape actions
    const tapeActionMatch = sub.match(/^\/tapes\/([^/]+)\/(move|assign)$/);
    if (method === 'POST' && tapeActionMatch) {
      const body = await readBody(req);
      return handleAdmitTask(lib, body, res);
    }

    if (method === 'GET' && sub === '/tapes') {
      return sendJson(res, 200, { library_serial: serial, namespace: lib.namespace, tapes: lib.tapes, items: lib.tapes, next: null });
    }

    const tapeItemMatch = sub.match(/^\/tapes\/([^/]+)$/);
    if (method === 'GET' && tapeItemMatch) {
      const barcode = decodeURIComponent(tapeItemMatch[1]);
      const tape = lib.tapes.find((t) => t.barcode === barcode);
      if (!tape) return sendJson(res, 404, { error: '磁带不存在' });
      return sendJson(res, 200, tape);
    }

    // Tasks & Unified Requests
    if (method === 'GET' && sub === '/tasks') {
      return sendJson(res, 200, { library_serial: serial, namespace: lib.namespace, tasks: lib.tasks, items: lib.tasks, next: null });
    }

    const taskCancelMatch = sub.match(/^\/tasks\/(\d+)\/([^/]+)\/cancel$/);
    if (method === 'POST' && taskCancelMatch) {
      const epoch = Number(taskCancelMatch[1]);
      const op = taskCancelMatch[2];
      const task = lib.tasks.find((t) => t.epoch === epoch && t.operation === op);
      if (!task) return sendJson(res, 404, { error: '管理任务不存在' });
      if (task.status === 'queued') {
        task.status = 'cancelled';
        task.updated_at_ms = nowMs();
        return sendJson(res, 200, task);
      }
      return sendJson(res, 409, { error: 'task_not_cancellable', detail: `当前状态 ${task.status} 不可取消` });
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

    if (method === 'POST' && sub === '/requests') {
      const body = await readBody(req);
      return handleAdmitTask(lib, body, res);
    }

    return sendJson(res, 404, { error: 'not_found', detail: `未匹配的带库接口: ${method} ${sub}` });
  } catch (err) {
    return sendJson(res, 400, { error: 'bad_request', detail: err instanceof Error ? err.message : String(err) });
  }
});

server.listen(PORT, HOST, () => {
  console.log(`[mock-ltfsd] listening on http://${HOST}:${PORT}`);
});
