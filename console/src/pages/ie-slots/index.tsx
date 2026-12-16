import React, { useEffect, useMemo, useRef, useState } from 'react';
import {
  Alert,
  Button,
  Card,
  Col,
  Descriptions,
  Drawer,
  Empty,
  Input,
  Modal,
  Row,
  Select,
  Space,
  Statistic,
  Table,
  Tag,
  Tooltip,
  Typography,
} from 'antd';
import type { ColumnsType } from 'antd/es/table';
import { SearchOutlined } from '@ant-design/icons';
import { PageHeaderBar, formatDisplayTime } from '@/components/PageHeaderBar';
import { MonoText } from '@/components/MonoText';
import { useLibraryContext } from '@/context/LibraryContext';
import { useTaskTracker } from '@/context/TaskTrackerContext';
import { formatUserFacingError } from '@/services/http';
import {
  extractTaskTarget,
  getTaskKind,
  getTaskKindLabel,
  isManagementTask,
  listTasks,
  TASK_STATUS_LABELS,
} from '@/services/tasksApi';
import type { ManagementTask } from '@/services/tasksApi';
import { loadIeInventory, moveBlock, prepareReturn } from './inventory';
import type { IeInventory, IeRow } from './inventory';

const label = (r: IeRow) => 'IE-' + String(r.display_index).padStart(2, '0');
const status = (r: IeRow) =>
  r.status === 'empty'
    ? '空闲'
    : r.status === 'unknown'
      ? '未知'
      : r.status === 'reserved'
        ? '已预留'
        : '已占用';
const pool = (r: IeRow) =>
  r.barcode ? (r.problem ? '未知' : r.pool_name || r.pool_id || '未分池') : '—';
const logical = (r: IeRow) =>
  r.barcode ? (r.problem ? '未知' : r.logical_library_name || r.logical_library_id || '未分配') : '—';
const kind = (r: IeRow) => (r.status === 'cleaning' ? '清洗带' : r.status === 'data' ? '数据带' : '—');

function RelatedTasks({ row }: { row: IeRow }) {
  const [items, setItems] = useState<ManagementTask[]>([]);
  const [cursor, setCursor] = useState<string>();
  const [next, setNext] = useState<string | null>(null);
  const [error, setError] = useState('');
  const [loading, setLoading] = useState(true);
  const [retry, setRetry] = useState(0);
  useEffect(() => {
    const controller = new AbortController();
    setLoading(true);
    setError('');
    void listTasks(row.serial, row.namespace, cursor, 100, controller.signal)
      .then((page) => {
        if (controller.signal.aborted) return;
        if (page.library_serial !== row.serial || page.namespace !== row.namespace)
          throw new Error('任务与目标带库不一致');
        const matches = page.items.filter(
          (t) => (t.request?.change?.barcode ?? extractTaskTarget(t)) === row.barcode,
        );
        setItems((old) => (cursor ? [...old, ...matches] : matches));
        setNext(page.next);
      })
      .catch((e) => {
        if (!controller.signal.aborted) setError(formatUserFacingError(e));
      })
      .finally(() => {
        if (!controller.signal.aborted) setLoading(false);
      });
    return () => controller.abort();
  }, [row, cursor, retry]);
  return (
    <Space direction="vertical" style={{ width: '100%' }}>
      <Table
        size="small"
        dataSource={items}
        loading={loading}
        rowKey="operation"
        pagination={false}
        locale={{ emptyText: '已查询的记录中暂无关联任务' }}
        columns={[
          {
            title: '任务',
            render: (_, t) => <Tooltip title={t.operation}>{getTaskKindLabel(getTaskKind(t))}</Tooltip>,
          },
          { title: '状态', render: (_, t) => TASK_STATUS_LABELS[t.status] },
          {
            title: '提交时间',
            render: (_, t) => {
              const at = new Date(t.created_at_millis);
              return Number.isFinite(at.getTime()) ? formatDisplayTime(at.toISOString()) : '—';
            },
          },
        ]}
      />
      {error ? (
        <Alert
          type="warning"
          message={error}
          action={<Button onClick={() => setRetry((v) => v + 1)}>重试</Button>}
        />
      ) : (
        next && (
          <Button disabled={loading} onClick={() => setCursor(next)}>
            继续查询下一页任务
          </Button>
        )
      )}
    </Space>
  );
}

function Identity({ row }: { row: IeRow }) {
  return (
    <Descriptions bordered size="small" column={1}>
      <Descriptions.Item label="物理带库">
        {row.libraryName}
        {row.libraryName !== row.serial && ' · ' + row.serial}
      </Descriptions.Item>
      <Descriptions.Item label="进出口槽位">
        {label(row)} · 地址 {row.address}
      </Descriptions.Item>
      <Descriptions.Item label="槽位状态">{status(row)}</Descriptions.Item>
      <Descriptions.Item label="磁带条码">{row.barcode || '—'}</Descriptions.Item>
      <Descriptions.Item label="介质类型">{kind(row)}</Descriptions.Item>
      <Descriptions.Item label="磁带所属逻辑库">{logical(row)}</Descriptions.Item>
      <Descriptions.Item label="所属磁带池">{pool(row)}</Descriptions.Item>
      <Descriptions.Item label="库存采集时间">{formatDisplayTime(row.observedAt)}</Descriptions.Item>
    </Descriptions>
  );
}

function ReturnDialog({
  row,
  onClose,
  onResult,
}: {
  row: IeRow;
  onClose: () => void;
  onResult: (message: string, unknown: boolean) => void;
}) {
  const { submitManagedMutation } = useTaskTracker();
  const { isReadOnly } = useLibraryContext();
  const [target, setTarget] = useState<string>();
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);
  const pending = useRef<AbortController | null>(null);
  useEffect(() => () => pending.current?.abort(), []);
  async function submit() {
    if (pending.current || isReadOnly) return;
    const controller = new AbortController();
    pending.current = controller;
    setBusy(true);
    setError('');
    try {
      const spec = await prepareReturn(row, target, controller.signal);
      if (controller.signal.aborted) return;
      const result = await submitManagedMutation(spec);
      if (
        result.outcome === 'unknown' ||
        !isManagementTask(result.data) ||
        result.data.operation !== spec.operation ||
        result.data.library_serial !== row.serial ||
        result.data.namespace !== row.namespace ||
        result.data.epoch !== spec.epoch
      ) {
        onResult(
          `磁带 ${row.barcode} 的移动结果待确认，请在操作跟踪中核对原请求 ${spec.operation}。`,
          true,
        );
      } else if (['failed', 'cancelled'].includes(result.data.status)) {
        onResult(
          `磁带 ${row.barcode} 的移入任务${TASK_STATUS_LABELS[result.data.status]}，请在操作跟踪中查看详情。`,
          true,
        );
      } else {
        onResult(`已提交磁带 ${row.barcode} 的移入任务，可在操作跟踪中查看结果。`, false);
      }
    } catch (e) {
      if (!controller.signal.aborted) setError(formatUserFacingError(e));
    } finally {
      pending.current = null;
      setBusy(false);
    }
  }
  return (
    <Modal
      open
      title="移入库内"
      okText="确认移动"
      cancelText="取消"
      onCancel={onClose}
      onOk={() => void submit()}
      confirmLoading={busy}
      closable={!busy}
      maskClosable={false}
      keyboard={!busy}
      cancelButtonProps={{ disabled: busy }}
      okButtonProps={{ disabled: isReadOnly || busy || !!error || (!!row.choices && !target) }}
    >
      <Space direction="vertical" size={16} style={{ width: '100%' }}>
        <Alert
          type="info"
          showIcon
          message="由带库核对并返回原归位槽"
          description="仅移动介质，不初始化磁带、不导入数据、不改变分池。没有可信归位槽或目标已占用时，带库将拒绝移动。"
        />
        <Identity row={row} />
        {row.choices && (
          <>
            <Typography.Text strong>目标逻辑带库</Typography.Text>
            <Select
              aria-label="目标逻辑带库"
              style={{ width: '100%' }}
              value={target}
              onChange={setTarget}
              disabled={busy}
              placeholder="选择原归位槽所在的逻辑带库"
              options={row.choices.map((l) => ({ value: l.id, label: l.name }))}
            />
            <Typography.Text type="secondary">只能返回该逻辑带库范围内的原归位槽。</Typography.Text>
          </>
        )}
        {error && (
          <Alert
            type="error"
            showIcon
            message={error}
            description="请关闭后刷新进出口库存，再核对目标。"
          />
        )}
      </Space>
    </Modal>
  );
}

export default function IeSlotsPage() {
  const {
    libraries,
    selectedLibrarySerial,
    loading: globalLoading,
    ready,
    error,
    isReadOnly,
    refreshAll,
  } = useLibraryContext();
  const { subscribeTaskTerminal, activeTasks, pendingIntents, openDrawer } = useTaskTracker();
  const targets = useMemo(
    () => libraries.filter((l) => !selectedLibrarySerial || l.library_serial === selectedLibrarySerial),
    [libraries, selectedLibrarySerial],
  );
  const [data, setData] = useState<IeInventory[]>([]);
  const [warnings, setWarnings] = useState<string[]>([]);
  const [loading, setLoading] = useState(true);
  const [refreshed, setRefreshed] = useState<string>();
  const [search, setSearch] = useState('');
  const [filter, setFilter] = useState('全部');
  const [detail, setDetail] = useState<IeRow>();
  const [moving, setMoving] = useState<IeRow>();
  const [notice, setNotice] = useState<{ text: string; unknown: boolean }>();
  useEffect(
    () =>
      subscribeTaskTerminal((t) => {
        if (
          targets.some((l) => l.library_serial === t.library_serial) &&
          ['media-move', 'library-rescan'].includes(getTaskKind(t))
        )
          void refreshAll();
      }),
    [targets, subscribeTaskTerminal, refreshAll],
  );
  useEffect(() => {
    setSearch('');
    setFilter('全部');
    setNotice(undefined);
  }, [selectedLibrarySerial]);
  useEffect(() => {
    const controller = new AbortController();
    setDetail(undefined);
    setMoving(undefined);
    setLoading(true);
    setWarnings([]);
    setData([]);
    void Promise.allSettled(targets.map((l) => loadIeInventory(l, controller.signal))).then(
      (results) => {
        if (controller.signal.aborted) return;
        const loaded: IeInventory[] = [];
        const issues: string[] = [];
        results.forEach((r, i) => {
          if (r.status === 'rejected')
            issues.push(targets[i].library_serial + ' · ' + formatUserFacingError(r.reason));
          else {
            loaded.push(r.value);
            if (r.value.warning) issues.push(r.value.warning);
          }
        });
        setData(loaded);
        setWarnings(issues);
        setLoading(false);
        setRefreshed(new Date().toISOString());
      },
    );
    return () => controller.abort();
  }, [targets]);
  const rows = data.flatMap((d) => d.rows);
  const missing = data.reduce((n, d) => n + d.missing, 0);
  const free = rows.filter((r) => r.status === 'empty').length;
  const occupied = rows.filter(
    (r) => r.status === 'data' || r.status === 'cleaning' || r.status === 'reserved',
  ).length;
  const unknown = rows.length - free - occupied + missing;
  const busy = globalLoading || loading;
  const filtered = rows.filter(
    (r) =>
      (filter === '全部' || status(r) === filter) &&
      [label(r), r.serial, r.libraryName, r.barcode, logical(r), pool(r)].some((t) =>
        t?.toLowerCase().includes(search.trim().toLowerCase()),
      ),
  );
  const blocked = (r: IeRow) => {
    if (isReadOnly || !ready || busy) return '暂时无法提交操作';
    if (
      activeTasks.some((t) => t.library_serial === r.serial && extractTaskTarget(t) === r.barcode) ||
      pendingIntents.some(
        (i) =>
          i.librarySerial === r.serial &&
          i.kind === 'media-move' &&
          i.path.includes('/' + encodeURIComponent(r.barcode!) + '/'),
      )
    )
      return '存在进行中或待确认的操作，请查看操作跟踪';
    return moveBlock(r);
  };
  const columns: ColumnsType<IeRow> = [
    {
      title: '物理带库',
      render: (_, r) => <Typography.Text title={r.serial}>{r.libraryName}</Typography.Text>,
    },
    {
      title: '槽位编号',
      render: (_, r) => (
        <Button type="link" style={{ padding: 0 }} onClick={() => setDetail(r)}>
          {label(r)}
        </Button>
      ),
    },
    {
      title: '状态',
      render: (_, r) => (
        <Tag color={r.status === 'empty' ? 'green' : r.status === 'unknown' ? 'default' : 'blue'}>
          {status(r)}
        </Tag>
      ),
    },
    {
      title: '磁带条码',
      render: (_, r) =>
        r.barcode ? (
          <Button type="link" style={{ padding: 0 }} onClick={() => setDetail(r)}>
            <MonoText>{r.barcode}</MonoText>
          </Button>
        ) : (
          '—'
        ),
    },
    { title: '介质类型', render: (_, r) => kind(r) },
    { title: '磁带所属逻辑库', render: (_, r) => logical(r) },
    { title: '所属磁带池', render: (_, r) => pool(r) },
    {
      title: '操作',
      render: (_, r) => (
        <Space size={4}>
          <Button type="link" size="small" onClick={() => setDetail(r)}>
            详情
          </Button>
          {r.barcode && (
            <Tooltip title={blocked(r)}>
              <span>
                <Button type="link" size="small" disabled={!!blocked(r)} onClick={() => setMoving(r)}>
                  移入库内
                </Button>
              </span>
            </Tooltip>
          )}
        </Space>
      ),
    },
  ];
  return (
    <>
      <PageHeaderBar
        title="进出口管理"
        breadcrumbs={[{ title: '带库管理' }, { title: '进出口管理' }]}
        subtitle="进出口由同一物理带库的所有逻辑带库共用。表中的逻辑带库和磁带池表示磁带归属。"
        inventoryCollectedAt={data.length === 1 ? data[0].observedAt : null}
        pageRefreshedAt={refreshed}
        onRefresh={() => void refreshAll()}
        refreshing={busy}
      />
      <Space direction="vertical" size={16} style={{ width: '100%' }}>
        {notice && (
          <Alert
            showIcon
            closable
            onClose={() => setNotice(undefined)}
            type={notice.unknown ? 'warning' : 'info'}
            message={notice.text}
            action={
              <Button size="small" onClick={openDrawer}>
                操作跟踪
              </Button>
            }
          />
        )}
        {(error || warnings.length > 0) && (
          <Alert
            type="warning"
            showIcon
            message="库存信息不完整，统计仅含已获取的数据"
            description={[error, ...warnings].filter(Boolean).join('。')}
          />
        )}
        <Row gutter={[16, 12]}>
          {[
            ['进出口槽位总数', rows.length + missing],
            ['空闲槽位', free],
            ['已占用槽位', occupied],
            ['状态未知', unknown],
          ].map(([title, value]) => (
            <Col xs={12} lg={6} key={title}>
              <Card size="small">
                <Statistic
                  title={title}
                  value={
                    busy ||
                    (!data.length && !!targets.length) ||
                    (!rows.length && !missing && !!warnings.length) ||
                    !!error
                      ? '—'
                      : value
                  }
                />
              </Card>
            </Col>
          ))}
        </Row>
        <Card
          title="共享进出口槽位"
          extra={
            <Space wrap>
              <Input
                allowClear
                prefix={<SearchOutlined />}
                aria-label="搜索进出口"
                placeholder="搜索带库、槽位或磁带条码"
                value={search}
                onChange={(e) => setSearch(e.target.value)}
              />
              <Select
                aria-label="槽位状态"
                style={{ minWidth: 116 }}
                value={filter}
                onChange={setFilter}
                options={['全部', '空闲', '已占用', '已预留', '未知'].map((value) => ({
                  value,
                  label: value === '全部' ? '全部状态' : value,
                }))}
              />
            </Space>
          }
        >
          <Table<IeRow>
            rowKey={(r) => r.serial + ':' + r.address}
            loading={busy}
            dataSource={filtered}
            columns={columns}
            scroll={{ x: 1040 }}
            pagination={{ pageSize: 20, hideOnSinglePage: true, showSizeChanger: false }}
            locale={{
              emptyText: (
                <Empty
                  image={Empty.PRESENTED_IMAGE_SIMPLE}
                  description={
                    rows.length
                      ? '没有匹配的槽位'
                      : warnings.length || error
                        ? '无法获取完整槽位信息'
                        : '当前范围没有进出口槽位'
                  }
                />
              ),
            }}
          />
        </Card>
      </Space>
      {detail && (
        <Drawer
          open
          width={610}
          title={detail.barcode ? '槽位与磁带详情' : '槽位详情'}
          onClose={() => setDetail(undefined)}
        >
          <Space direction="vertical" size={16} style={{ width: '100%' }}>
            <Identity row={detail} />
            {detail.barcode && blocked(detail) && (
              <Alert type="info" message={blocked(detail)} showIcon />
            )}
            {detail.barcode && (
              <>
                <Typography.Text strong>磁带关联任务</Typography.Text>
                <RelatedTasks row={detail} />
              </>
            )}
          </Space>
        </Drawer>
      )}
      {moving && (
        <ReturnDialog
          row={moving}
          onClose={() => setMoving(undefined)}
          onResult={(text, unknown) => {
            setMoving(undefined);
            setNotice({ text, unknown });
          }}
        />
      )}
    </>
  );
}
