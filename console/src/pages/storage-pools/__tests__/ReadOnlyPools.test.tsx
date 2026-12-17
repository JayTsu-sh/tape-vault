import React from 'react';
import { render, screen } from '@testing-library/react';
import ReadOnlyPools from '../ReadOnlyPools';

jest.mock('@/context/LibraryContext', () => {
  const libraries = ['A', 'B'].map((library_serial) => ({ library_serial, namespace: 'ns' }));
  return { useLibraryContext: () => ({ libraries, loading: false }) };
});
jest.mock('../../pools/PoolTapePicker', () => ({ loadInventory: async () => { throw Error('库存不可用'); } }));

const originalFetch = global.fetch;
afterEach(() => { global.fetch = originalFetch; });

test('两座逻辑库分别分页，另一物理库游标循环不影响已成功的库', async () => {
  const seen: string[] = [];
  global.fetch = jest.fn(async (url: string, init?: RequestInit) => {
    const path = new URL(url, 'http://localhost');
    const serial = path.pathname.split('/')[3];
    const headers = new Headers(init?.headers);
    const scope = headers.get('x-tapers-logical-library');
    const logical = path.pathname.endsWith('/logical-libraries');
    const cursor = path.searchParams.get('after');
    if (!logical) {
      if (path.searchParams.has('scope')) throw Error('后端不提供物理库汇总接口');
      if (serial === 'A' && !scope) throw Error('缺少逻辑库范围');
      seen.push([serial, scope, cursor].join('/'));
    }
    const id = scope + '-' + (cursor ?? 'first');
    const data = {
      library_serial: serial,
      namespace: 'ns',
      items: logical ? (serial === 'A' ? [{ id: 'L1' }, { id: 'L2' }] : []) : [{ id, name: id }],
      next: logical ? null : serial === 'B' || !cursor ? 'second' : null,
    };
    return { ok: true, status: 200, headers: new Headers(), text: async () => JSON.stringify(data) };
  }) as unknown as typeof fetch;
  render(<ReadOnlyPools />);
  expect(await screen.findByText('L2-second')).toBeInTheDocument();
  expect(screen.getByText('L1-first')).toBeInTheDocument();
  expect(screen.getByText('L1-second')).toBeInTheDocument();
  expect(screen.getByText('L2-first')).toBeInTheDocument();
  expect(screen.getAllByText('容量未知（库存不可用）')).toHaveLength(4);
  expect(screen.getByText(/B 查询失败/)).toBeInTheDocument();
  expect(seen.sort()).toEqual(['A/L1/', 'A/L1/second', 'A/L2/', 'A/L2/second', 'B//', 'B//second']);
});
