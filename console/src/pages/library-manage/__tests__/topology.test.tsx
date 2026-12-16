import React from 'react';
import { render } from '@testing-library/react';
import Grid from '../Grid';
import { belongs, compatibleScope } from '../inventory';
import type { Cell, Snapshot } from '../inventory';

const snapshot = {
  logical: [
    { id: 'A', resources: { drives: ['D1'], storage_slots: [1] } },
    { id: 'B', resources: { drives: ['D2'], storage_slots: [2] } },
  ],
  lib: { logical_partitioning_enabled: true },
} as Snapshot;
const drive: Cell = {
  zone: '驱动器',
  label: 'D1',
  address: 100,
  status: '空闲',
};
const slot: Cell = { zone: '存储槽', label: '01', address: 1, status: '空闲' };
const other = { ...slot, address: 2 };
const shared: Cell = { ...slot, zone: '运维槽位', address: 3 };

test('高亮逻辑库时保留其他槽位，单选独立，共享进出口没有分区标记', () => {
  const view = render(
    <Grid
      cells={[drive, slot, other, shared]}
      click={jest.fn()}
      selected={['存储槽2']}
      highlight={(cell) => belongs(cell, snapshot.logical[0])}
    />,
  );
  const buttons = view.getAllByRole('button');
  expect(buttons.map((b) => b.dataset.highlighted)).toEqual(['true', 'true', 'false', undefined]);
  expect(buttons.map((b) => b.getAttribute('aria-pressed'))).toEqual([
    'false',
    'false',
    'true',
    'false',
  ]);
  expect(belongs({ ...shared, address: 1 }, snapshot.logical[0])).toBe(false);
});

test('有分区时装载限同一逻辑库，归属缺失不可回退', () => {
  expect(compatibleScope(slot, drive, snapshot)).toBe(true);
  expect(compatibleScope(other, drive, snapshot)).toBe(false);
  expect(compatibleScope(shared, drive, snapshot)).toBe(false);
  expect(compatibleScope(slot, drive, { ...snapshot, logical: [] })).toBe(false);
});
