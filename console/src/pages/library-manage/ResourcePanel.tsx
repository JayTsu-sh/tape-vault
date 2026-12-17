import React, { useState } from 'react';
import {
  Alert,
  Button,
  Card,
  Descriptions,
  Popconfirm,
  Space,
  Typography,
} from 'antd';
import { useLibraryContext } from '@/context/LibraryContext';
import { useTaskTracker } from '@/context/TaskTrackerContext';
import { formatUserFacingError } from '@/services/http';
import { generateOperationUuid } from '@/services/tasksApi';
import { buildDeleteLogicalLibraryAction } from '@/services/logicalLibrariesApi';
import type { LogicalLibraryRecord } from '@/services/logicalLibrariesApi';
import { getLibraryDisplayName } from '@/services/librariesApi';
import { resolveTapePoolName, formatCapacityBytes } from '@/services/tapesApi';
import type { EnrichedTape } from '@/services/tapesApi';
import { ownerOf } from './inventory';
import { TapeMovementPreview } from './TapeMovementPreview';
import type { Cell, Snapshot } from './inventory';

interface Props {
  snapshot: Snapshot;
  node?: Cell;
  logical?: LogicalLibraryRecord;
  storage: Cell[];
  drives: Cell[];
  ie: Cell[];
  edit: () => void;
  deleted: () => void;
  reload: () => void;
}

export function ResourcePanel({
  snapshot,
  node,
  logical,
  storage,
  drives,
  ie,
  edit,
  deleted,
  reload,
}: Props) {
  const { lib } = snapshot;
  const { namespace, epoch, isReadOnly, selectedLibrarySerial } = useLibraryContext();
  const { submitManagedMutation, activeTasks, openDrawer, pendingIntents } = useTaskTracker();
  const [sending, busy] = useState(false);
  const [error, fail] = useState('');
  const serial = lib.library_serial;
  const drive = node?.zone === '驱动器';
  const shared = node?.zone === '运维槽位';
  const owner = node ? ownerOf(node, snapshot.logical) : logical;
  const unassigned = !!node && !shared && snapshot.logical.length > 0 && !owner;
  const active = activeTasks.filter((t) => t.library_serial === serial);
  const occupied = (c: Cell) =>
    active.some((t) =>
      [t.request?.change?.drive, t.request?.change?.serial, t.request?.change?.barcode].some(
        (v) => !!v && (v === c.label || v === c.barcode),
      ),
    );
  const pending = pendingIntents.some((i) => i.librarySerial === serial);
  const blocked =
    unassigned ||
    sending ||
    isReadOnly ||
    !namespace ||
    namespace !== lib.namespace ||
    serial !== selectedLibrarySerial ||
    epoch == null ||
    !!snapshot.scopeBlock ||
    snapshot.stale ||
    !!snapshot.previewAt ||
    pending ||
    !!(node && occupied(node));
  const tapeAt = (c?: Cell) =>
    c?.barcode
      ? (lib.inventory?.volumes?.find(
          (t) => t.barcode === c.barcode && t.address === c.address,
        ) as unknown as EnrichedTape | undefined)
      : undefined;
  const tape = tapeAt(node);
  const isCleaning = node?.status === '清洗带' || tape?.cleaning;
  const remove = async () => {
    if (!namespace || !logical || blocked) return;
    busy(true);
    try {
      const r = await submitManagedMutation(
        buildDeleteLogicalLibraryAction(serial, namespace, logical.id, logical.name, {
          operation: generateOperationUuid(),
          revision: logical.revision,
        }),
      );
      if (r.outcome === 'confirmed') deleted();
      else fail('结果待确认，请核对原操作');
    } catch (e) {
      fail(formatUserFacingError(e));
    } finally {
      busy(false);
    }
  };
  const item = (label: string, value: React.ReactNode) => (
    <Descriptions.Item label={label}>{value ?? '—'}</Descriptions.Item>
  );
  return (
    <Space direction="vertical" size={14} style={{ width: '100%' }}>
      <Card title="资源详情" size="small">
        <Descriptions column={1} size="small">
          {item(
            '资源',
            node ? node.zone + ' ' + node.label : logical?.name || getLibraryDisplayName(lib),
          )}
          {node && item('地址', node.address)}
          {node && item('状态', node.status)}
          {node &&
            item(
              '归属',
              shared
                ? '物理带库共享'
                : owner?.name || (snapshot.logical.length ? '未分配' : getLibraryDisplayName(lib)),
            )}
          {node?.barcode && item('磁带', node.barcode)}
          {tape && item('类型', isCleaning ? '清洗带' : tape.media_type)}
          {tape && item('存储池', resolveTapePoolName(tape) ?? (tape.presence ? '未分配' : '未提供'))}
          {tape &&
            typeof tape.usable === 'number' &&
            item('容量', formatCapacityBytes(tape.usable))}
          {tape && shared && item('磁带归属', tape.logical_library_name || '—')}
          {!node && logical && item('驱动器', logical.resources.drives.join('、'))}
          {!node && logical && item('存储槽位', logical.resources.storage_slots.length)}
          {!node && !logical && item('型号', lib.model)}
          {!node && !logical && item('序列号', serial)}
        </Descriptions>
      </Card>
      <Card size="small" title="资源操作">
        <Space direction="vertical" style={{ width: '100%' }} size={10}>
          {error && <Alert message={error} type="warning" />}
          {pending && <Alert message="有操作结果待核对" type="warning" />}
          {unassigned && (
            <Alert
              type="warning"
              message="该资源尚未分配。请先新建或编辑逻辑带库，将资源分配后再使用。"
            />
          )}
          {node && occupied(node) && <Alert message="任务执行中，完成后自动刷新" type="info" />}
          {!node && logical && (
            <>
              <Button block disabled={blocked} onClick={edit}>
                编辑逻辑带库
              </Button>
              <Popconfirm
                title={'删除逻辑带库 ' + logical.name + '？'}
                onConfirm={remove}
                disabled={blocked}
              >
                <Button block danger disabled={blocked}>
                  删除逻辑带库
                </Button>
              </Popconfirm>
            </>
          )}
          {!node && !logical && <Button block onClick={reload}>刷新库存</Button>}
          {node && !isCleaning && !unassigned && (
            <TapeMovementPreview snapshot={snapshot} node={node} storage={storage} drives={drives} ie={ie} />
          )}
          {isCleaning && <Typography.Text type="secondary">清洗带不支持数据带操作</Typography.Text>}
          {node && !unassigned && !drive && !node.barcode && (
            <Typography.Text type="secondary">
              {shared ? '运维槽位可供移出磁带使用' : '请选择有磁带的槽位或驱动器进行操作'}
            </Typography.Text>
          )}
          <Button block onClick={openDrawer}>
            操作跟踪{active.length ? ' · ' + active.length : ''}
          </Button>
        </Space>
      </Card>
    </Space>
  );
}
