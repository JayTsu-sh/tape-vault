import React, { useState } from 'react';
import {
  Alert,
  Button,
  Card,
  Descriptions,
  Popconfirm,
  Select,
  Space,
  Typography,
  message,
} from 'antd';
import { useLibraryContext } from '@/context/LibraryContext';
import { useTaskTracker } from '@/context/TaskTrackerContext';
import { mockMode } from '@/services/mockMode';
import { formatUserFacingError } from '@/services/http';
import { buildManagementRequest, generateOperationUuid } from '@/services/tasksApi';
import { buildDeleteLogicalLibraryAction } from '@/services/logicalLibrariesApi';
import type { LogicalLibraryRecord } from '@/services/logicalLibrariesApi';
import { getLibraryDisplayName } from '@/services/librariesApi';
import { resolveTapePoolId, formatCapacityBytes } from '@/services/tapesApi';
import type { EnrichedTape } from '@/services/tapesApi';
import type { SubmitStatefulActionParams } from '@/services/pendingIntents';
import { TapeActionDrawers } from '../tapes/TapeActionDrawers';
import type { TapeActionType } from '../tapes/TapeDetailDrawer';
import { compatibleScope, ownerOf } from './inventory';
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
  const [action, setAction] = useState<TapeActionType | null>(null);
  const [choice, choose] = useState<string>();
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
  const canLoad = (c: Cell) => {
    const t = tapeAt(c);
    return (
      c.status === '已占用' &&
      t &&
      !t.blacklisted &&
      !t.cleaning &&
      !t.offline &&
      t.online !== false &&
      !t.task_id &&
      !occupied(c)
    );
  };
  const targets =
    node && !shared
      ? (drive
          ? storage.filter(canLoad)
          : drives.filter((c) => c.enabled && c.status === '空闲' && !occupied(c))
        ).filter((c) => compatibleScope(c, node, snapshot))
      : [];
  const target = targets.find((t) => t.label === choice) ?? targets[0];
  const source = drive ? target : node;
  const destination = drive ? node : target;
  const loaded = drive && node.barcode;
  const isCleaning = node?.status === '清洗带' || tape?.cleaning;
  const pool = tape && resolveTapePoolId(tape);
  const [api, context] = message.useMessage();
  async function submit(spec: SubmitStatefulActionParams) {
    if (blocked) return;
    busy(true);
    fail('');
    try {
      const res = await submitManagedMutation(spec);
      setAction(null);
      if (res.outcome === 'unknown') {
        fail('结果待确认，请在操作跟踪中核对原任务');
        return;
      }
      api.success('任务已提交，完成后自动刷新拓扑');
    } catch (e) {
      fail(formatUserFacingError(e));
      setAction(null);
    } finally {
      busy(false);
    }
  }
  function command(summary: string, change: Record<string, unknown>) {
    if (!mockMode || blocked || !namespace || epoch == null) return;
    const body = buildManagementRequest({ library: serial, namespace, epoch, change });
    return submit({
      librarySerial: serial,
      namespace,
      epoch,
      operation: body.operation,
      method: 'POST',
      kind: String(change.kind),
      summary,
      path: '/libraries/' + encodeURIComponent(serial) + '/admin/mock-topology',
      body,
    });
  }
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
  const load = mockMode && node && !loaded && !shared && (drive ? node.enabled && node.status === '空闲' : canLoad(node)) && (
    <>
      {target && (
        <>
          <Typography.Text type="secondary">{drive ? '选择磁带' : '目标驱动器'}</Typography.Text>
          <Select
            style={{ width: '100%' }}
            aria-label={drive ? '选择磁带' : '目标驱动器'}
            value={target.label}
            onChange={choose}
            options={targets.map((t) => ({
              value: t.label,
              label: drive ? t.barcode + ' · 槽位 ' + t.label : t.label,
            }))}
          />
        </>
      )}
      <Popconfirm
        disabled={!target || blocked}
        title={'将 ' + (source?.barcode || '') + ' 装载到 ' + (destination?.label || '') + '？'}
        okText="确认装载"
        onConfirm={() =>
          command('装载磁带', {
            kind: 'media-move',
            drive: destination?.label,
            source: source?.address,
            barcode: source?.barcode,
            destination: 'drive',
          })
        }
      >
        <Button block type="primary" disabled={!target || blocked}>
          装载到驱动器
        </Button>
      </Popconfirm>
      {!target && (
        <Typography.Text type="secondary">
          {drive ? '当前范围没有可装载的磁带' : '当前范围没有空闲驱动器'}
        </Typography.Text>
      )}
    </>
  );

  return (
    <Space direction="vertical" size={14} style={{ width: '100%' }}>
      {context}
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
          {tape && item('介质组', tape.media_group || (mockMode ? '未加入' : '未提供'))}
          {tape &&
            item(
              '存储池',
              tape.storage_pool ||
                tape.pool_name ||
                (mockMode || tape.presence ? '未分配' : '未提供'),
            )}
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
          {!node && !logical && (
            <>
              <Button block onClick={reload}>
                刷新库存
              </Button>
              {mockMode && (
                <Popconfirm
                  title={'重新盘点 ' + serial + '？'}
                  disabled={blocked}
                  onConfirm={() => command('重新盘点', { kind: 'library-rescan' })}
                >
                  <Button block disabled={blocked}>
                    重新盘点
                  </Button>
                </Popconfirm>
              )}
            </>
          )}
          {!unassigned && load}
          {mockMode && !unassigned && loaded && (
            <Popconfirm
              title={'将 ' + node.barcode + ' 卸载回原槽位？'}
              okText="确认卸载"
              disabled={blocked}
              onConfirm={() =>
                command('卸载回原槽位', {
                  kind: 'media-move',
                  barcode: node.barcode,
                  drive: node.label,
                  source: node.address,
                  destination: 'homeslot',
                })
              }
            >
              <Button type="primary" block disabled={blocked}>
                卸载回原槽位
              </Button>
            </Popconfirm>
          )}
          {mockMode && !unassigned && drive && !loaded && node.enabled != null && node.status !== '未知' && (
            <Popconfirm
              title={(node.enabled ? '禁用' : '启用') + '驱动器 ' + node.label + '？'}
              disabled={blocked}
              onConfirm={() =>
                command('变更驱动器状态', {
                  kind: 'drive',
                  serial: node.label,
                  patch: { enabled: !node.enabled },
                })
              }
            >
              <Button block disabled={blocked}>
                {node.enabled ? '禁用驱动器' : '启用驱动器'}
              </Button>
            </Popconfirm>
          )}
          {mockMode && !unassigned && tape && !drive && !isCleaning && (
            <>
              <Button
                block
                disabled={blocked || (!shared && !ie.some((c) => c.status === '空闲'))}
                onClick={() => setAction(shared ? 'move_home' : 'move_ie')}
              >
                {shared ? '移入库内' : '移至运维槽位'}
              </Button>
              {!shared && !ie.some((c) => c.status === '空闲') && (
                <Typography.Text type="secondary">运维槽位暂无空位</Typography.Text>
              )}
              {pool && (
                <>
                  <Button block disabled={blocked} onClick={() => setAction('validate')}>
                    校验磁带
                  </Button>
                  <Button
                    block
                    disabled={blocked}
                    onClick={() =>
                      setAction(tape.offline || tape.online === false ? 'online' : 'offline')
                    }
                  >
                    {tape.offline || tape.online === false ? '磁带上线' : '磁带下线'}
                  </Button>
                </>
              )}
            </>
          )}
          {isCleaning && <Typography.Text type="secondary">清洗带不支持数据带操作</Typography.Text>}
          {node && !unassigned && !drive && !node.barcode && (
            <Typography.Text type="secondary">
              {shared ? '运维槽位可供移出磁带使用' : '请选择有磁带的槽位或驱动器进行操作'}
            </Typography.Text>
          )}
          {node && !mockMode && (
            <Typography.Text type="secondary">设备控制仅在模拟环境开放</Typography.Text>
          )}
          <Button block onClick={openDrawer}>
            操作跟踪{active.length ? ' · ' + active.length : ''}
          </Button>
        </Space>
      </Card>
      {mockMode && tape && action && (
        <TapeActionDrawers
          action={action}
          tape={tape}
          librarySerial={serial}
          namespace={namespace}
          epoch={epoch}
          logicalLibrary={tape.logical_library_id ?? owner?.id}
          pools={[]}
          submitting={sending}
          onClose={() => setAction(null)}
          onSubmitMutation={submit}
        />
      )}
    </Space>
  );
}
