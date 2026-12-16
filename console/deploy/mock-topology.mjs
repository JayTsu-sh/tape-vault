// Only the isolated console preview accepts these commands.
export function transfer(lib, change) {
  const drive = lib.drives.find((d) => d.serial === change.drive);
  const tape = lib.tapes.find((t) => t.barcode === change.barcode);
  if (!drive || !tape || tape.presence !== 'observed' || tape.address !== change.source)
    throw Error('磁带或驱动器位置已变化');
  const owner = lib.logicalLibraries.find((l) => l.resources.drives.includes(drive.serial));
  const loading = change.destination === 'drive';
  const home = loading ? tape.address : tape.home;
  const slotOwner = lib.logicalLibraries.find((l) => l.resources.storage_slots.includes(home));
  if (
    lib.logical_partitioning_enabled &&
    (!owner || owner !== slotOwner || owner.id !== tape.logical_library_id)
  )
    throw Error('驱动器与磁带不在同一逻辑库');
  const stamp = new Date().toISOString();
  if (loading) {
    if (
      drive.barcode ||
      lib.drivePolicies[drive.serial]?.enabled === false ||
      tape.location_kind !== 'slot' ||
      tape.cleaning ||
      tape.offline ||
      tape.blacklisted ||
      tape.online === false ||
      !lib.all_storage_slots.includes(home)
    )
      throw Error('驱动器或介质不可装载');
    tape.home = home;
    tape.address = drive.address;
    tape.location_kind = 'drive';
    tape.location = {
      kind: 'drive',
      address: drive.address,
      drive_serial: drive.serial,
      source_address: home,
      label: '驱动器 ' + drive.serial,
    };
  } else {
    if (
      change.destination !== 'homeslot' ||
      tape.location_kind !== 'drive' ||
      drive.barcode !== tape.barcode ||
      drive.address !== tape.address ||
      !lib.all_storage_slots.includes(home) ||
      lib.tapes.some((t) => t.location_kind === 'slot' && t.address === home)
    )
      throw Error('无法确认原归位槽空闲');
    tape.address = home;
    tape.location_kind = 'slot';
    tape.location = { kind: 'slot', address: home, slot_number: home, label: '存储槽 ' + home };
  }
  const barcode = loading ? tape.barcode : null;
  Object.assign(drive, {
    barcode,
    loaded_barcode: barcode,
    volume: barcode,
    mount_state: loading ? 'loaded' : 'empty',
    observed_at: stamp,
    state: loading ? 'ready' : 'idle',
    service_state: loading ? 'ready' : 'idle',
  });
  lib.inventory_collected_at = stamp;
  return { barcode: tape.barcode, drive: drive.serial, destination: change.destination };
}

// Logical groups use the physical serial for routing, not as their allocation scope.
export function creationBlock(lib) {
  const pool = lib.pools.find((p) => !p.logical_library_id && !p.logical_library);
  const tape = lib.tapes.find(
    (t) => !t.logical_library_id && (t.media_group || t.storage_pool || t.pool_id || t.assignment),
  );
  const pending = Object.values(lib.poolCreates || {}).some(
    (p) => !p.logical_library && p.status === 'running',
  );
  if (!pool && !tape && !pending) return null;
  const usage = [
    tape?.media_group && '介质组「' + tape.media_group + '」',
    (pool || tape?.storage_pool) && '存储池「' + (pool?.name || tape.storage_pool) + '」',
  ]
    .filter(Boolean)
    .join('、');
  return (
    '物理带库已被' +
    (usage || '介质组或存储池') +
    '直接使用，请先解除所有直接引用，再创建逻辑带库。'
  );
}

export function eligibleResources(lib, free) {
  return {
    drives: free.drives.filter((d) => !lib.drives.find((x) => x.serial === d)?.barcode),
    storage_slots: free.storage_slots.filter(
      (a) =>
        !lib.tapes.some((t) => t.home === a || (t.location_kind === 'slot' && t.address === a)),
    ),
  };
}

export function validateAllocation(lib, free, proposed, current) {
  const eligible = eligibleResources(lib, free);
  for (const key of ['drives', 'storage_slots']) {
    const requested = proposed?.[key] ?? [];
    const owned = current?.[key] ?? [];
    if (
      !Array.isArray(requested) ||
      new Set(requested).size !== requested.length ||
      requested.some((id) => !owned.includes(id) && !eligible[key].includes(id))
    )
      return '所选资源已分配或被占用，请刷新并重新选择';
    if (current) {
      const movable = eligibleResources(lib, current)[key];
      if (owned.some((id) => !requested.includes(id) && !movable.includes(id)))
        return '无法移除有磁带或归位引用的资源';
    }
  }
  return null;
}

export function scopeBlock(lib, change) {
  if (change.kind === 'media-move' && !change.drive && change.destination) {
    const tape = lib.tapes.find((t) => t.barcode === change.barcode);
    const returning = change.destination === 'homeslot';
    if (!tape || tape.presence !== 'observed' || tape.cleaning ||
        tape.location_kind !== (returning ? 'shared_ie' : 'slot') ||
        tape.address !== change.source) return '磁带位置或介质已变化，请刷新后重新确认';
    if (returning && !Number.isInteger(tape.home)) return '缺少可信归位槽';
    if ((tape.pool_id ?? tape.assignment?.pool ?? null) !== change.pool ||
        (tape.assignment?.volume ?? null) !== change.volume ||
        (tape.assignment?.revision ?? null) !== change.revision)
      return '磁带归属或版本已变化，请刷新后重新确认';
  }
  if (!lib.logical_partitioning_enabled && !lib.logicalLibraries.length) return null;
  const serial = change.kind === 'drive' ? change.serial : change.drive;
  const driveOwner =
    serial && lib.logicalLibraries.find((l) => l.resources.drives.includes(serial));
  if (serial && !driveOwner) return '驱动器尚未分配给逻辑带库，无法直接使用';
  if (!change.barcode) return null;
  const tape = lib.tapes.find((t) => t.barcode === change.barcode);
  const owner = lib.logicalLibraries.find((l) => l.id === tape?.logical_library_id);
  const slot = tape?.location_kind === 'slot' ? tape.address : tape?.home;
  if (
    !owner ||
    (slot != null && !owner.resources.storage_slots.includes(slot)) ||
    (serial && driveOwner !== owner)
  )
    return '磁带和目标资源必须归属同一逻辑带库';
  if (
    change.kind === 'media-assign' &&
    !lib.pools.some((p) => p.id === change.pool && p.logical_library_id === owner.id)
  )
    return '存储池与磁带归属不一致';
  return null;
}
