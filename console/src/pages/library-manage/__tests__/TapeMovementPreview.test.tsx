import React from 'react';
import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { TapeMovementPreview } from '../TapeMovementPreview';
import type { Cell, Snapshot } from '../inventory';

const snapshot: Snapshot = { lib: { library_serial: 'LIB-A' }, logical: [], stale: false };

it.each([
  ['存储槽', '移至运维槽位', '本库运维槽位'],
  ['运维槽位', '移入库内', '原归位槽'],
  ['驱动器', '卸载回原槽位', '原归位槽'],
] as const)('%s 可预览 %s，打开和关闭均无 API 请求', async (zone, label, destination) => {
  const originalFetch = global.fetch;
  const fetchMock = jest.fn();
  global.fetch = fetchMock as unknown as typeof fetch;
  const node: Cell = { zone, label: '01', address: 1, status: '已占用', barcode: 'T00001L8' };

  try {
    render(<TapeMovementPreview snapshot={snapshot} node={node} storage={[]} drives={[]} ie={[]} />);
    fireEvent.click(screen.getByRole('button', { name: label }));
    const dialog = within(await screen.findByRole('dialog'));
    expect(dialog.getByText('T00001L8')).toBeInTheDocument();
    expect(dialog.getByText(destination)).toBeInTheDocument();
    expect(dialog.queryByRole('button', { name: '确认移动' })).not.toBeInTheDocument();
    fireEvent.click(dialog.getByRole('button', { name: /关\s*闭/ }));
    await waitFor(() => expect(screen.queryByRole('dialog')).not.toBeInTheDocument());
    expect(fetchMock).not.toHaveBeenCalled();
  } finally {
    global.fetch = originalFetch;
  }
});
