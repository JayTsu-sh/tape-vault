import test from 'node:test';
import assert from 'node:assert/strict';
import { creationBlock, scopeBlock, validateAllocation } from './mock-topology.mjs';

const partition = { id: 'A1', resources: { drives: ['D1'], storage_slots: [1] } };
const lib = {
  drives: [{ serial: 'D1' }, { serial: 'D2' }],
  logical_partitioning_enabled: true,
  logicalLibraries: [partition],
  pools: [{ name: 'PA', logical_library_id: 'A1' }],
  tapes: [
    { barcode: 'T1', location_kind: 'slot', address: 1, logical_library_id: 'A1', media_group: 'G1' },
    { barcode: 'T2', location_kind: 'slot', address: 2 },
  ],
};

test('直接归属物理库的介质组或存储池各自阻止创建，逻辑库内的引用不影响继续划分', () => {
  assert.equal(creationBlock(lib), null);
  assert.match(creationBlock({ ...lib, tapes: [{ media_group: 'G2' }] }), /G2/);
  assert.match(creationBlock({ ...lib, pools: [{ name: 'PB' }] }), /PB/);
});

test('剩余驱动器和磁带须先归属逻辑库，不能通过物理库直接使用', () => {
  assert.match(scopeBlock(lib, { kind: 'drive', serial: 'D2' }), /未分配/);
  assert.match(scopeBlock(lib, { kind: 'media-move', barcode: 'T2' }), /逻辑带库/);
  assert.equal(scopeBlock(lib, { kind: 'drive', serial: 'D1' }), null);
  const free = { drives: ['D2'], storage_slots: [2, 3] };
  assert.equal(validateAllocation(lib, free, { drives: ['D2'], storage_slots: [3] }), null);
  assert.match(validateAllocation(lib, free, { drives: ['D1'] }), /已分配/);
  assert.match(validateAllocation(lib, free, { storage_slots: [2] }), /占用/);
});

test('模拟归位必须核对来源、原槽和归属版本，不能重复受理旧移动', () => {
  const tape = { barcode: 'T', location_kind: 'shared_ie', address: 2, presence: 'observed',
    home: 4, assignment: { revision: 3, pool: 'P', volume: 'V' } };
  const move = { kind: 'media-move', destination: 'homeslot', barcode: 'T', source: 2,
    pool: 'P', volume: 'V', revision: 3 };
  const check = (changes, request = move) =>
    scopeBlock({ logicalLibraries: [], tapes: [{ ...tape, ...changes }] }, request);
  assert.equal(check({}), null);
  assert.match(check({ home: undefined }), /归位/);
  assert.match(check({ address: 3 }), /位置/);
  assert.match(check({ location_kind: 'slot' }), /位置/);
  assert.match(check({}, { ...move, revision: 2 }), /归属/);
});
