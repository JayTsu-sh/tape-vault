import React from 'react';
import { render, screen } from '@testing-library/react';
import ReadOnlyPools from '../ReadOnlyPools';

jest.mock('@/context/LibraryContext', () => {
  const libraries = ['A', 'B'].map((library_serial) => ({ library_serial, namespace: 'ns' }));
  return { useLibraryContext: () => ({ libraries, loading: false }) };
});
jest.mock('../../pools/PoolTapePicker', () => ({ loadInventory: async () => [] }));
jest.mock('@/services/poolsApi', () => ({
  listPools: async (serial: string, namespace: string, options: { after?: string; scope?: string }) => {
    if (options.scope !== 'physical') throw Error('缺少物理库汇总范围');
    const id = options.after ?? 'first';
    return {
      library_serial: serial,
      namespace,
      items: [{ id, name: serial + '-' + id }],
      next: serial === 'B' || !options.after ? 'second' : null,
    };
  },
}));

test('单库游标循环时标明失败范围，其他库继续显示第二页结果', async () => {
  render(<ReadOnlyPools />);
  expect(await screen.findByText('A-second')).toBeInTheDocument();
  expect(screen.getByText('A-first')).toBeInTheDocument();
  expect(screen.getByText(/B 查询失败/)).toBeInTheDocument();
  expect(screen.queryByText('B-first')).not.toBeInTheDocument();
});
