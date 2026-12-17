// Optional self-contained console preview. No upstream network requests.
import { isDeepStrictEqual } from 'node:util';
import { readFileSync, readdirSync } from 'node:fs';
import { join } from 'node:path';
import { randomUUID } from 'node:crypto';

export function createPreview({
  root,
  state,
  available,
  receipts,
  sendJson,
  readBody,
  makeTaskRecord,
}) {
  const assets = new Map(
    readdirSync(root)
      .filter((name) => /\.(js|css|woff2?|svg|png|ico)$/.test(name))
      .map((name) => [name, readFileSync(join(root, name))]),
  );
  const html = readFileSync(join(root, 'index.html'), 'utf8').replace(
    '</head>',
    '<meta name="tape-vault-mode" content="mock"></head>',
  );
  const a = state.libraries['LIB-A'],
    b = state.libraries['LIB-B'];
  const [first, second] = a.logicalLibraries;
  a.name = '归档中心 A';
  b.name = '容灾中心 B';
  a.all_storage_slots = Array.from({ length: 28 }, (_, i) => i + 1);
  b.all_storage_slots = Array.from({ length: 20 }, (_, i) => i + 1);
  first.resources.storage_slots.push(13, 14, 15, 16, 17, 18, 19, 20);
  second.resources.storage_slots.push(21, 22, 23, 24);
  a.tapes.find((t) => t.barcode === 'AA003L8').home = 3;
  a.tapes[0].home = 1;
  a.tapes[1].home = 2;
  b.all_ie_slots = [1, 2, 3, 4];
  function add(lib, addr, gen, extra = {}) {
    const ll = lib.logicalLibraries.find((l) => l.resources.storage_slots.includes(addr));
    const size = { 7: 6, 8: 12, 9: 18 }[gen] * 1e12;
    const tape = {
      barcode: lib.library_serial.slice(-1) + String(addr).padStart(5, '0') + 'L' + gen,
      library_serial: lib.library_serial,
      purpose: 'data',
      cleaning: false,
      presence: 'observed',
      media_type: 'LTO-' + gen,
      status: 'unassigned',
      online: true,
      blacklisted: false,
      location: { kind: 'slot', slot_number: addr, address: addr, label: '存储槽 ' + addr },
      location_kind: 'slot',
      address: addr,
      home: addr,
      logical_library_id: ll?.id ?? null,
      logical_library_name: ll?.name ?? null,
      pool_id: null,
      pool_name: null,
      assignment: null,
      usable: size,
      used: 0,
      available: size,
      capacity_unit: 'bytes',
      capacity_source: 'mam',
      capacity: { total_bytes: size, used_bytes: 0, remaining_bytes: size },
      policy: { revision: 0, online: true, blacklisted: false },
      observation: { observed_at: lib.inventory_collected_at },
      ...extra,
    };
    lib.tapes.push(tape);
    return tape;
  }
  for (const slot of [13, 14, 15, 16, 17, 18, 21, 22, 23, 24]) add(a, slot, slot % 2 ? 8 : 9);
  add(a, 6, 7);
  add(a, 7, 8);
  add(a, 19, 8, { blacklisted: true, status: 'blacklisted' });
  for (let i = 2; i <= 13; i++) add(b, i, i % 2 ? 8 : 9);
  add(b, 14, 8, { online: false, offline: true, status: 'offline' });
  add(b, 15, 8, {
    barcode: 'CLN002L8',
    purpose: 'cleaning',
    cleaning: true,
    media_type: 'CLN',
    usable: null,
    available: null,
    capacity: null,
  });
  add(b, 16, 9, {
    address: 1,
    location_kind: 'shared_ie',
    location: { kind: 'shared_ie', address: 1, slot_number: 1, label: '共享进出口 01' },
  });
  b.tasks.push(
    makeTaskRecord({
      library_serial: b.library_serial,
      namespace: b.namespace,
      epoch: b.epoch,
      operation: randomUUID(),
      change: { kind: 'media-validate', barcode: 'B00014L8' },
      status: 'failed',
      stage: '介质离线',
      result: { error: 'offline', detail: '磁带离线，请上线后重试' },
      created_at_millis: Date.now() - 600000,
      completed_at_millis: Date.now() - 590000,
    }),
  );
  function group(name, lib, positions) {
    const ll = lib.logicalLibraries.find((l) => l.resources.storage_slots.includes(positions[0]));
    return {
      name,
      serial: lib.library_serial,
      namespace: lib.namespace,
      logicalId: ll?.id,
      logicalName: ll?.name,
      tapes: positions.map((address) => {
        const t = lib.tapes.find((t) => t.location_kind === 'slot' && t.address === address);
        return {
          zone: '存储槽',
          label: String(address),
          address,
          barcode: t.barcode,
          status: '已占用',
          bytes: t.usable,
          media: t.media_type,
        };
      }),
    };
  }
  const groups = [
    group('长期归档 A1', a, [13, 14]),
    group('月度备份 A2', a, [21, 22]),
    group('异地归档 B', b, [2, 3]),
    group('增量备份 B', b, [4, 5]),
    group('项目归档 B', b, [6, 7]),
  ];
  let resources = {
    groups,
    pools: [{ name: '跨库归档池', groups: [groups[0].name, groups[2].name] }],
  };
  // Project existing tape assignments into the same pool/group model as new plans.
  function includeAssignedPools() {
    for (const lib of Object.values(state.libraries)) {
      for (const pool of lib.pools) {
        const tapes = lib.tapes.filter((t) => t.pool_id === pool.id);
        if (!tapes.length || resources.pools.some((p) => p.name === pool.name)) continue;
        const name = pool.name + ' 介质组';
        resources.groups.push({
          name,
          serial: lib.library_serial,
          namespace: lib.namespace,
          logicalId: tapes[0].logical_library_id ?? undefined,
          logicalName: tapes[0].logical_library_name ?? undefined,
          tapes: tapes.map((t) => ({
            barcode: t.barcode,
            media: t.media_type,
            bytes: t.usable,
            zone: '存储槽',
            address: t.home ?? t.address,
            label: t.barcode,
            status: '已分配',
          })),
        });
        resources.pools.push({ name: pool.name, groups: [name], bound: true });
      }
    }
  }
  includeAssignedPools();
  function apply() {
    for (const lib of Object.values(state.libraries))
      for (const t of lib.tapes) {
        const g = resources.groups.find(
          (g) => g.serial === lib.library_serial && g.tapes.some((x) => x.barcode === t.barcode),
        );
        t.media_group = g?.name;
        t.storage_pool = g && resources.pools.find((p) => p.groups.includes(g.name))?.name;
      }
  }
  apply();
  const initial = structuredClone({ state, available, resources });
  let revision = randomUUID();
  function check(next) {
    const used = new Set(),
      names = new Set(),
      pools = new Set(),
      members = new Set();
    const assigned = new Set();
    for (const old of resources.pools.filter((p) => p.bound)) {
      const unchanged = next.pools.find((p) => p.name === old.name);
      if (!isDeepStrictEqual(unchanged, old)) throw Error('存储池仍有已分配磁带');
      for (const name of old.groups) {
        const original = resources.groups.find((g) => g.name === name);
        if (!isDeepStrictEqual(next.groups.find((g) => g.name === name), JSON.parse(JSON.stringify(original))))
          throw Error('已分配磁带的介质组不可更改');
        assigned.add(name);
      }
    }
    for (const g of next.groups) {
      const lib = state.libraries[g.serial];
      if (
        !lib ||
        g.namespace !== lib.namespace ||
        !g.name.trim() ||
        names.has(g.name) ||
        !g.tapes.length
      )
        throw Error('介质组名称或带库无效');
      names.add(g.name);
      if (assigned.has(g.name)) continue;
      const ll = lib.logicalLibraries.find((l) => l.id === g.logicalId);
      if ((lib.logical_partitioning_enabled || g.logicalId) && !ll) throw Error('逻辑带库已变化');
      for (const c of g.tapes) {
        const t = lib.tapes.find((t) => t.barcode === c.barcode);
        if (
          !t ||
          used.has(t) ||
          t.assignment ||
          t.pool_id ||
          t.cleaning ||
          t.offline ||
          t.blacklisted ||
          t.presence !== 'observed' ||
          t.logical_library_id !== (g.logicalId ?? null) ||
          (!t.media_group &&
            (t.location_kind !== 'slot' ||
              t.address !== c.address ||
              (ll && !ll.resources.storage_slots.includes(t.address))))
        )
          throw Error('介质归属或状态已变化，请重新核对');
        used.add(t);
      }
    }
    for (const p of next.pools) {
      if (!p.name.trim() || pools.has(p.name) || !p.groups.length)
        throw Error('存储池名称或成员无效');
      if (
        !Array.isArray(p.groups) ||
        p.groups.length > 3 ||
        p.groups.some((id) => typeof id !== 'string' || !id)
      )
        throw Error('存储池仅支持 1 至 3 个副本，每个副本选择一个介质组');
      const old = resources.pools.find((v) => v.name === p.name);
      if (p.bound && !old?.bound) throw Error('不能自行指定已分配状态');
      if (old && old.groups.length !== p.groups.length) throw Error('存储池创建后不可更改副本数');
      pools.add(p.name);
      for (const name of p.groups) {
        if (!names.has(name) || members.has(name)) throw Error('介质组已被引用或不存在');
        members.add(name);
      }
    }
  }
  const handler = async (req, res, url) => {
    res.setHeader('Cache-Control', 'no-store');
    res.setHeader('X-Tape-Vault-Mode', 'mock');
    const path = url.pathname;
    const respond = (code, body) => sendJson(res, code, body);
    if (path === '/') {
      res.writeHead(302, { Location: '/console/overview' });
      res.end();
      return;
    }
    if (path.startsWith('/console/') && req.method === 'GET') {
      const name = path.slice(9);
      const data = assets.get(name);
      if (!data && /\.[a-z0-9]+$/i.test(name) && name !== 'index.html')
        return respond(404, { error: 'unknown_asset' });
      const ext = name.split('.').pop();
      res.setHeader(
        'Content-Type',
        data
          ? {
              js: 'text/javascript',
              css: 'text/css',
              svg: 'image/svg+xml',
              woff2: 'font/woff2',
              png: 'image/png',
            }[ext] || 'application/octet-stream'
          : 'text/html; charset=utf-8',
      );
      res.end(data || html);
      return;
    }
    if (path === '/api/mock/reset' && req.method === 'POST') {
      const fresh = structuredClone(initial);
      Object.assign(state, fresh.state);
      available.clear();
      receipts.clear();
      fresh.available.forEach((v, k) => available.set(k, v));
      resources = fresh.resources;
      revision = randomUUID();
      return respond(200, { reset: true });
    }
    if (path === '/api/mock/resources') {
      if (req.method === 'PUT') {
        const body = await readBody(req);
        if (body.revision !== revision)
          return respond(409, { error: '模拟数据已更新，请刷新页面' });
        check(body.resources);
        resources = body.resources;
        revision = randomUUID();
        apply();
      } else if (req.method !== 'GET') return respond(405, { error: 'method' });
      return respond(200, { revision, resources });
    }
    return respond(404, { error: 'mock_route_missing', detail: '模拟环境未提供此接口' });
  };
  handler.checkAssignment = (lib, tape, pool) => {
    const group = resources.groups.find((item) => item.serial === lib.library_serial &&
      item.namespace === lib.namespace && item.tapes.some((member) => member.barcode === tape.barcode));
    if (group && !resources.pools.some((item) => item.bound && item.groups.includes(group.name))) {
      throw Error('磁带已加入介质组，请先移除该成员');
    }
    if (resources.pools.some((item) => item.name === pool.name && !item.bound) ||
        resources.groups.some((item) => item.name === pool.name + ' 介质组' &&
          !resources.pools.some((plan) => plan.bound && plan.groups.includes(item.name)))) {
      throw Error('同名存储池或介质组已存在');
    }
  };
  handler.refreshAssignments = () => {
    const generated = new Set(resources.pools.filter((pool) => pool.bound).flatMap((pool) => pool.groups));
    resources = {
      pools: resources.pools.filter((pool) => !pool.bound),
      groups: resources.groups.filter((group) => !generated.has(group.name)),
    };
    includeAssignedPools();
    apply();
    revision = randomUUID();
  };
  return handler;
}
