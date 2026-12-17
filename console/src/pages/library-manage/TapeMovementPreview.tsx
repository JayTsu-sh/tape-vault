import React, { useState } from 'react';
import { Alert, Button, Descriptions, Modal, Select, Space } from 'antd';
import { getLibraryDisplayName } from '@/services/librariesApi';
import { ownerOf } from './inventory';
import type { Cell, Snapshot } from './inventory';

interface Props {
  snapshot: Snapshot;
  node: Cell;
  storage: Cell[];
  drives: Cell[];
  ie: Cell[];
}

type Movement = 'export' | 'return' | 'load' | 'unload';

const movementLabels: Record<Movement, string> = {
  export: '移至运维槽位',
  return: '移入库内',
  load: '装载到驱动器',
  unload: '卸载回原槽位',
};

function location(cell: Cell) {
  return `${cell.zone} ${cell.label}`;
}

export function TapeMovementPreview({ snapshot, node, storage, drives, ie }: Props) {
  const [movement, setMovement] = useState<Movement>();
  const [choice, setChoice] = useState<number>();
  const isDrive = node.zone === '驱动器';
  const owner = ownerOf(node, snapshot.logical);
  const needsLogicalScope = snapshot.logical.length > 0 || snapshot.lib.logical_partitioning_enabled;
  const inSameScope = (cell: Cell) =>
    needsLogicalScope ? !!owner && ownerOf(cell, snapshot.logical)?.id === owner.id : !snapshot.scopeBlock;

  const options = movement === 'load'
    ? isDrive
      ? storage.filter((cell) => cell.status === '已占用' && cell.barcode && inSameScope(cell))
      : drives.filter((cell) => cell.status === '空闲' && cell.enabled !== false && inSameScope(cell))
    : [];
  const selected = options.find((cell) => cell.address === choice);
  const barcode = movement === 'load' && isDrive ? selected?.barcode : node.barcode;
  const source = movement === 'load' && isDrive ? selected && location(selected) : location(node);
  const destination = movement === 'export' ? '本库运维槽位'
    : movement === 'load' ? isDrive ? location(node) : selected && location(selected)
      : '原归位槽';

  function open(next: Movement) {
    setChoice(undefined);
    setMovement(next);
  }

  return (
    <>
      {node.barcode && !isDrive && (
        <Button block onClick={() => open(node.zone === '运维槽位' ? 'return' : 'export')}>
          {node.zone === '运维槽位' ? movementLabels.return : movementLabels.export}
        </Button>
      )}
      {(node.zone === '存储槽' && node.barcode || isDrive && node.status === '空闲') && (
        <Button block onClick={() => open('load')}>{movementLabels.load}</Button>
      )}
      {isDrive && node.barcode && (
        <Button block onClick={() => open('unload')}>{movementLabels.unload}</Button>
      )}
      <Modal
        open={!!movement}
        title={movement ? movementLabels[movement] : undefined}
        onCancel={() => setMovement(undefined)}
        footer={<Button type="primary" onClick={() => setMovement(undefined)}>关闭</Button>}
        destroyOnHidden
      >
        {movement && (
          <Space direction="vertical" size={12} style={{ width: '100%' }}>
            <Alert type="info" showIcon message="操作预览，当前无法提交移动" />
            {snapshot.stale && <Alert type="warning" message="当前库存已过期，位置仅供参考" />}
            {movement === 'export' && !ie.some((cell) => cell.status === '空闲') && (
              <Alert type="warning" message="当前库存中没有可确认的空闲运维槽位" />
            )}
            {movement === 'load' && (
              <Select
                aria-label={isDrive ? '选择磁带' : '目标驱动器'}
                placeholder={isDrive ? '选择磁带' : '选择目标驱动器'}
                value={choice}
                onChange={setChoice}
                options={options.map((cell) => ({
                  value: cell.address,
                  label: cell.barcode ? `${cell.barcode} · ${location(cell)}` : location(cell),
                }))}
                notFoundContent={isDrive ? '当前范围暂无可选磁带' : '当前范围暂无空闲驱动器'}
                style={{ width: '100%' }}
              />
            )}
            <Descriptions bordered size="small" column={1}>
              <Descriptions.Item label="物理带库">{getLibraryDisplayName(snapshot.lib)}</Descriptions.Item>
              <Descriptions.Item label="磁带条码">{barcode ?? '—'}</Descriptions.Item>
              <Descriptions.Item label="当前位置">{source ?? '—'}</Descriptions.Item>
              <Descriptions.Item label="目标位置">{destination ?? '—'}</Descriptions.Item>
            </Descriptions>
          </Space>
        )}
      </Modal>
    </>
  );
}
