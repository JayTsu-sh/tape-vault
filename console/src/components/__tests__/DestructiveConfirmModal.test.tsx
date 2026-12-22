import React from 'react';
import { render, screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { DestructiveConfirmModal } from '../DestructiveConfirmModal';

describe('DestructiveConfirmModal', () => {
  it('blocks submission until risk checkbox is checked, then invokes onConfirm', async () => {
    const onConfirm = jest.fn();
    const onCancel = jest.fn();
    const user = userEvent.setup();

    render(
      <DestructiveConfirmModal
        open
        title="确认删除存储池"
        actionLabel="删除存储池"
        librarySerial="LIB01"
        targetLabel="archive-pool"
        impactSummary="此操作将永久删除空存储池配置且不可逆。"
        onConfirm={onConfirm}
        onCancel={onCancel}
      />,
    );

    expect(screen.getByText('确认删除存储池')).toBeInTheDocument();
    expect(screen.getByText('删除存储池')).toBeInTheDocument();
    expect(screen.getByText('LIB01')).toBeInTheDocument();
    expect(screen.getByText('archive-pool')).toBeInTheDocument();
    expect(screen.getByText('此操作将永久删除空存储池配置且不可逆。')).toBeInTheDocument();

    const confirmBtn = screen.getByRole('button', { name: /确认执行/ });
    expect(confirmBtn).toBeDisabled();

    await user.click(confirmBtn);
    expect(onConfirm).not.toHaveBeenCalled();

    const checkbox = screen.getByRole('checkbox');
    await user.click(checkbox);
    expect(confirmBtn).toBeEnabled();

    await user.click(confirmBtn);
    expect(onConfirm).toHaveBeenCalledTimes(1);
  });

  it('requires both checkbox and exact typed target when requireTypedTarget is set', async () => {
    const onConfirm = jest.fn();
    const user = userEvent.setup();

    render(
      <DestructiveConfirmModal
        open
        title="确认磁带回收（Reclaim）"
        actionLabel="磁带回收"
        librarySerial="LIB01"
        targetLabel="T00001L8"
        impactSummary="回收完成后将重新初始化磁带 T00001L8，源带原有内容不可恢复。"
        requireTypedTarget="T00001L8"
        onConfirm={onConfirm}
        onCancel={jest.fn()}
      />,
    );

    const confirmBtn = screen.getByRole('button', { name: /确认执行/ });
    const checkbox = screen.getByRole('checkbox');
    const input = screen.getByPlaceholderText('请输入 T00001L8 以确认');

    expect(confirmBtn).toBeDisabled();

    // Only checkbox checked -> still disabled
    await user.click(checkbox);
    expect(confirmBtn).toBeDisabled();

    // Wrong target typed -> still disabled
    await user.type(input, 'T00002L8');
    expect(confirmBtn).toBeDisabled();

    // Exact target typed -> enabled
    await user.clear(input);
    await user.type(input, 'T00001L8');
    expect(confirmBtn).toBeEnabled();

    await user.click(confirmBtn);
    expect(onConfirm).toHaveBeenCalledTimes(1);
  });
});
