import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  Alert,
  Button,
  Card,
  Descriptions,
  Drawer,
  Popconfirm,
  Select,
  Space,
  Table,
  Tooltip,
  Typography,
  message,
} from 'antd';
import type { ColumnsType } from 'antd/es/table';
import { ReloadOutlined } from '@ant-design/icons';
import { useLibraryContext } from '@/context/LibraryContext';
import { useTaskTracker } from '@/context/TaskTrackerContext';
import { MonoText } from '@/components/MonoText';
import { StatusPill } from '@/components/StatusPill';
import type { StatusPillTone } from '@/components/StatusPill';
import { ApiError } from '@/services/http';
import type { PendingIntent } from '@/services/pendingIntents';
import { cancelTask, listTasks } from '@/services/tasksApi';
import type { ManagementTask, ManagementTaskStatus } from '@/services/tasksApi';

const PAGE_LIMIT = 100;

const STATUS_META: Record<ManagementTaskStatus, { label: string; tone: StatusPillTone }> = {
  queued: { label: '排队中', tone: 'neutral' },
  running: { label: '运行中', tone: 'warning' },
  succeeded: { label: '已成功', tone: 'ok' },
  failed: { label: '已失败', tone: 'error' },
  cancelled: { label: '已取消', tone: 'neutral' },
};

const STATUS_FILTER_OPTIONS = [
  { value: 'all', label: '全部状态' },
  { value: 'queued', label: '排队中 (queued)' },
  { value: 'running', label: '运行中 (running)' },
  { value: 'succeeded', label: '已成功 (succeeded)' },
  { value: 'failed', label: '已失败 (failed)' },
  { value: 'cancelled', label: '已取消 (cancelled)' },
];

function formatMillis(ms: number | null | undefined): string {
  if (!ms) {
    return '-';
  }
  try {
    return new Date(ms).toLocaleString('zh-CN', { hour12: false });
  } catch {
    return String(ms);
  }
}

function formatIso(iso: string | undefined): string {
  if (!iso) {
    return '-';
  }
  try {
    return new Date(iso).toLocaleString('zh-CN', { hour12: false });
  } catch {
    return iso;
  }
}

function getTaskKind(task: ManagementTask): string {
  const kind = task.request?.change?.kind;
  return typeof kind === 'string' && kind.length > 0 ? kind : '-';
}

function extractBackendError(task: ManagementTask): string | null {
  if (!task.result || typeof task.result !== 'object') {
    return null;
  }
  const err = task.result.error;
  const detail = task.result.detail;
  if (typeof err === 'string' && typeof detail === 'string' && detail !== err) {
    return `${err}：${detail}`;
  }
  if (typeof detail === 'string') {
    return detail;
  }
  if (typeof err === 'string') {
    return err;
  }
  if (task.status === 'failed') {
    return JSON.stringify(task.result);
  }
  return null;
}

function formatApiError(err: unknown): string {
  if (err instanceof ApiError) {
    return err.detail && err.detail !== err.error ? `${err.error}：${err.detail}` : err.error;
  }
  return err instanceof Error ? err.message : String(err);
}

const TasksPage: React.FC = () => {
  const { selectedLibrary, namespace } = useLibraryContext();
  const {
    pendingIntents,
    retryIntent,
    checkIntentStatus,
    dismissIntent,
    subscribeTaskTerminal,
  } = useTaskTracker();

  const [msgApi, msgContextHolder] = message.useMessage();
  const [tasks, setTasks] = useState<ManagementTask[]>([]);
  const [nextCursor, setNextCursor] = useState<string | null>(null);
  const [cursorStack, setCursorStack] = useState<(string | undefined)[]>([undefined]);
  const [statusFilter, setStatusFilter] = useState<string>('all');
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [selectedTask, setSelectedTask] = useState<ManagementTask | null>(null);
  const [cancellingOp, setCancellingOp] = useState<string | null>(null);
  const [busyIntentOp, setBusyIntentOp] = useState<string | null>(null);

  const requestSeqRef = useRef(0);
  const cursorStackRef = useRef(cursorStack);
  cursorStackRef.current = cursorStack;

  const fetchPage = useCallback(
    async (serial: string, ns: string, cursor: string | undefined) => {
      const seq = requestSeqRef.current + 1;
      requestSeqRef.current = seq;
      setLoading(true);
      setError(null);
      try {
        const res = await listTasks(serial, ns, cursor, PAGE_LIMIT);
        if (requestSeqRef.current !== seq) {
          return;
        }
        setTasks(res.items ?? []);
        setNextCursor(res.next ?? null);
      } catch (err) {
        if (requestSeqRef.current !== seq) {
          return;
        }
        setTasks([]);
        setNextCursor(null);
        setError(formatApiError(err));
      } finally {
        if (requestSeqRef.current === seq) {
          setLoading(false);
        }
      }
    },
    [],
  );

  // Reset cursor stack whenever active physical library or catalog namespace changes
  useEffect(() => {
    setCursorStack([undefined]);
    setNextCursor(null);
    setSelectedTask(null);
    if (selectedLibrary && namespace) {
      void fetchPage(selectedLibrary, namespace, undefined);
    } else {
      setTasks([]);
    }
  }, [selectedLibrary, namespace, fetchPage]);

  // Auto-refresh current page when a tracked background task reaches terminal state
  useEffect(() => {
    return subscribeTaskTerminal((task) => {
      if (selectedLibrary && namespace && task.library_serial === selectedLibrary) {
        const currentCursor = cursorStackRef.current[cursorStackRef.current.length - 1];
        void fetchPage(selectedLibrary, namespace, currentCursor);
      }
    });
  }, [selectedLibrary, namespace, fetchPage, subscribeTaskTerminal]);

  const handleRefresh = useCallback(() => {
    if (!selectedLibrary || !namespace) {
      return;
    }
    const currentCursor = cursorStack[cursorStack.length - 1];
    void fetchPage(selectedLibrary, namespace, currentCursor);
  }, [selectedLibrary, namespace, cursorStack, fetchPage]);

  const handleNextPage = useCallback(() => {
    if (!selectedLibrary || !namespace || !nextCursor) {
      return;
    }
    const nextStack = [...cursorStack, nextCursor];
    setCursorStack(nextStack);
    void fetchPage(selectedLibrary, namespace, nextCursor);
  }, [selectedLibrary, namespace, nextCursor, cursorStack, fetchPage]);

  const handlePrevPage = useCallback(() => {
    if (!selectedLibrary || !namespace || cursorStack.length <= 1) {
      return;
    }
    const nextStack = cursorStack.slice(0, -1);
    const prevCursor = nextStack[nextStack.length - 1];
    setCursorStack(nextStack);
    void fetchPage(selectedLibrary, namespace, prevCursor);
  }, [selectedLibrary, namespace, cursorStack, fetchPage]);

  const handleCancelTask = useCallback(
    async (task: ManagementTask) => {
      if (!selectedLibrary || !namespace || task.status !== 'queued') {
        return;
      }
      setCancellingOp(task.operation);
      try {
        const updated = await cancelTask(selectedLibrary, namespace, task.epoch, task.operation);
        setTasks((prev) =>
          prev.map((item) => (item.operation === updated.operation ? updated : item)),
        );
        setSelectedTask((prev) => (prev?.operation === updated.operation ? updated : prev));
        msgApi.success(`已取消任务 ${updated.operation}`);
      } catch (err) {
        msgApi.error(`取消任务失败：${formatApiError(err)}`);
      } finally {
        setCancellingOp(null);
      }
    },
    [selectedLibrary, namespace, msgApi],
  );

  const handleCheckIntent = useCallback(
    async (intent: PendingIntent) => {
      setBusyIntentOp(intent.operation);
      try {
        const res = await checkIntentStatus(intent);
        if (res.state === 'terminal') {
          msgApi.success(`服务端已确认该操作到达终态，已自动清理待核对意图`);
          handleRefresh();
        } else if (res.state === 'active') {
          msgApi.info(`服务端已接纳该操作，已转入活跃任务追踪`);
          handleRefresh();
        } else if (res.state === 'not_found') {
          msgApi.warning(`服务端未找到该操作（404），可按原操作 ID 重试或显式移除`);
        } else if (res.state === 'no_status_endpoint') {
          msgApi.warning(`该操作缺少状态查询路径，请直接按原操作 ID 重试`);
        } else {
          msgApi.error(`查询状态仍失败：${formatApiError(res.error)}`);
        }
      } finally {
        setBusyIntentOp(null);
      }
    },
    [checkIntentStatus, handleRefresh, msgApi],
  );

  const handleRetryIntent = useCallback(
    async (intent: PendingIntent) => {
      setBusyIntentOp(intent.operation);
      try {
        const res = await retryIntent(intent);
        if (res.outcome === 'confirmed') {
          msgApi.success(`按原操作 ID 重试成功：${intent.operation}`);
          handleRefresh();
        } else {
          msgApi.warning(`重试结果仍未知，已继续保留原待核对意图`);
        }
      } catch (err) {
        msgApi.error(`服务端拒绝该操作：${formatApiError(err)}`);
      } finally {
        setBusyIntentOp(null);
      }
    },
    [retryIntent, handleRefresh, msgApi],
  );

  const libraryPendingIntents = useMemo(() => {
    if (!selectedLibrary) {
      return pendingIntents;
    }
    return pendingIntents.filter((item) => item.librarySerial === selectedLibrary);
  }, [pendingIntents, selectedLibrary]);

  const filteredTasks = useMemo(() => {
    if (statusFilter === 'all') {
      return tasks;
    }
    return tasks.filter((task) => task.status === statusFilter);
  }, [tasks, statusFilter]);

  const pendingColumns: ColumnsType<PendingIntent> = [
    {
      title: '原操作 ID',
      dataIndex: 'operation',
      key: 'operation',
      render: (op: string) => <MonoText copyable>{op}</MonoText>,
    },
    {
      title: '操作类型',
      dataIndex: 'kind',
      key: 'kind',
      render: (kind: string) => <MonoText>{kind}</MonoText>,
    },
    {
      title: '操作摘要',
      dataIndex: 'summary',
      key: 'summary',
    },
    {
      title: '管理代次',
      dataIndex: 'epoch',
      key: 'epoch',
      width: 90,
      render: (epoch?: number) => <MonoText>{epoch ?? '-'}</MonoText>,
    },
    {
      title: '本地状态',
      dataIndex: 'status',
      key: 'status',
      width: 110,
      render: (status: PendingIntent['status']) => (
        <StatusPill tone={status === 'result_unknown' ? 'warning' : 'neutral'}>
          {status === 'result_unknown' ? '结果未知' : '发送中'}
        </StatusPill>
      ),
    },
    {
      title: '最近错误',
      dataIndex: 'lastError',
      key: 'lastError',
      ellipsis: true,
      render: (text?: string) => (text ? <MonoText>{text}</MonoText> : '-'),
    },
    {
      title: '创建时间',
      dataIndex: 'createdAt',
      key: 'createdAt',
      width: 170,
      render: (iso: string) => formatIso(iso),
    },
    {
      title: '恢复操作',
      key: 'actions',
      width: 280,
      render: (_, intent) => {
        const busy = busyIntentOp === intent.operation;
        return (
          <Space size={6} wrap>
            <Button size="small" loading={busy} onClick={() => void handleCheckIntent(intent)}>
              查询状态
            </Button>
            <Button
              size="small"
              type="primary"
              loading={busy}
              onClick={() => void handleRetryIntent(intent)}
            >
              按原操作 ID 重试
            </Button>
            {intent.serverNotFound ? (
              <Popconfirm
                title="确认移除该待核对意图？"
                description="服务端已返回 404 确认未接纳该操作，移除后本地不再保留。"
                okText="确认移除"
                cancelText="取消"
                onConfirm={() => {
                  dismissIntent(intent.operation);
                  msgApi.info('已移除待核对意图');
                }}
              >
                <Button size="small" danger disabled={busy}>
                  移除
                </Button>
              </Popconfirm>
            ) : (
              <Tooltip title="仅在服务端查询返回 404 确认未接纳后允许移除">
                <Button size="small" danger disabled>
                  移除
                </Button>
              </Tooltip>
            )}
          </Space>
        );
      },
    },
  ];

  const taskColumns: ColumnsType<ManagementTask> = [
    {
      title: '操作 ID',
      dataIndex: 'operation',
      key: 'operation',
      render: (op: string) => <MonoText copyable>{op}</MonoText>,
    },
    {
      title: '操作类型',
      key: 'kind',
      width: 150,
      render: (_, task) => <MonoText>{getTaskKind(task)}</MonoText>,
    },
    {
      title: '管理代次',
      dataIndex: 'epoch',
      key: 'epoch',
      width: 90,
      render: (epoch: number) => <MonoText>{epoch}</MonoText>,
    },
    {
      title: '状态',
      dataIndex: 'status',
      key: 'status',
      width: 110,
      render: (status: ManagementTaskStatus) => {
        const meta = STATUS_META[status] ?? { label: status, tone: 'neutral' as StatusPillTone };
        return <StatusPill tone={meta.tone}>{meta.label}</StatusPill>;
      },
    },
    {
      title: '创建时间',
      dataIndex: 'created_at_millis',
      key: 'created_at_millis',
      width: 175,
      render: (ms: number) => formatMillis(ms),
    },
    {
      title: '完成时间',
      dataIndex: 'completed_at_millis',
      key: 'completed_at_millis',
      width: 175,
      render: (ms: number | null) => formatMillis(ms),
    },
    {
      title: '操作',
      key: 'actions',
      width: 150,
      render: (_, task) => {
        const isQueued = task.status === 'queued';
        const disabledReason =
          task.status === 'running'
            ? '执行中任务不可直接取消，须由对应设备执行器安全取消'
            : '终态任务不可取消';

        return (
          <Space size={8}>
            <Button size="small" type="link" onClick={() => setSelectedTask(task)}>
              详情
            </Button>
            {isQueued ? (
              <Button
                size="small"
                danger
                loading={cancellingOp === task.operation}
                onClick={() => void handleCancelTask(task)}
              >
                取消
              </Button>
            ) : (
              <Tooltip title={disabledReason}>
                <Button size="small" danger disabled>
                  取消
                </Button>
              </Tooltip>
            )}
          </Space>
        );
      },
    },
  ];

  const selectedBackendError = selectedTask ? extractBackendError(selectedTask) : null;

  return (
    <Space direction="vertical" size={16} style={{ width: '100%' }}>
      {msgContextHolder}

      {libraryPendingIntents.length > 0 && (
        <Card
          style={{ borderColor: '#ffd591', borderRadius: 6 }}
          title="待核对意图（结果未知）"
          extra={
            <Typography.Text type="secondary">
              共 {libraryPendingIntents.length} 条本地持久化记录，重试将严格保留原操作 UUID 与规范请求体
            </Typography.Text>
          }
        >
          <Table<PendingIntent>
            rowKey="operation"
            size="small"
            pagination={false}
            columns={pendingColumns}
            dataSource={libraryPendingIntents}
          />
        </Card>
      )}

      <Card
        style={{ borderColor: '#e0e7ef', borderRadius: 6 }}
        title={
          <Space>
            <span>管理任务账本</span>
            <Typography.Text type="secondary" style={{ fontSize: 13, fontWeight: 400 }}>
              物理带库：<MonoText>{selectedLibrary ?? '-'}</MonoText>
            </Typography.Text>
          </Space>
        }
        extra={
          <Space>
            <Select
              aria-label="按任务状态筛选"
              style={{ width: 170 }}
              value={statusFilter}
              onChange={setStatusFilter}
              options={STATUS_FILTER_OPTIONS}
            />
            <Button icon={<ReloadOutlined />} onClick={handleRefresh} loading={loading}>
              刷新
            </Button>
          </Space>
        }
      >
        {error && (
          <Alert
            type="error"
            showIcon
            style={{ marginBottom: 12 }}
            message="加载管理任务列表失败"
            description={<MonoText>{error}</MonoText>}
          />
        )}

        <Table<ManagementTask>
          rowKey={(record) => `${record.epoch}-${record.operation}`}
          loading={loading}
          columns={taskColumns}
          dataSource={filteredTasks}
          pagination={false}
          locale={{ emptyText: '当前物理带库暂无管理任务' }}
        />

        <div
          style={{
            display: 'flex',
            justifyContent: 'space-between',
            alignItems: 'center',
            marginTop: 14,
          }}
        >
          <Typography.Text type="secondary">
            第 {cursorStack.length} 页 · 固定每页 {PAGE_LIMIT} 条（服务端游标分页）
          </Typography.Text>
          <Space>
            <Button disabled={cursorStack.length <= 1 || loading} onClick={handlePrevPage}>
              上一页
            </Button>
            <Button disabled={!nextCursor || loading} onClick={handleNextPage}>
              下一页
            </Button>
          </Space>
        </div>
      </Card>

      <Drawer
        title="管理任务详情"
        placement="right"
        width={620}
        open={Boolean(selectedTask)}
        onClose={() => setSelectedTask(null)}
        destroyOnHidden
        extra={
          selectedTask &&
          (selectedTask.status === 'queued' ? (
            <Button
              danger
              loading={cancellingOp === selectedTask.operation}
              onClick={() => void handleCancelTask(selectedTask)}
            >
              取消任务
            </Button>
          ) : (
            <Tooltip
              title={
                selectedTask.status === 'running'
                  ? '执行中任务不可直接取消，须由对应设备执行器安全取消'
                  : '终态任务不可取消'
              }
            >
              <Button danger disabled>
                取消任务
              </Button>
            </Tooltip>
          ))
        }
      >
        {selectedTask && (
          <Space direction="vertical" size={16} style={{ width: '100%' }}>
            {selectedBackendError && (
              <Alert
                type="error"
                showIcon
                message="后端错误详情"
                description={<MonoText>{selectedBackendError}</MonoText>}
              />
            )}

            <Descriptions bordered size="small" column={1}>
              <Descriptions.Item label="操作 ID">
                <MonoText copyable>{selectedTask.operation}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="状态">
                <StatusPill tone={STATUS_META[selectedTask.status]?.tone ?? 'neutral'}>
                  {STATUS_META[selectedTask.status]?.label ?? selectedTask.status}
                </StatusPill>
              </Descriptions.Item>
              <Descriptions.Item label="物理带库">
                <MonoText>{selectedTask.library_serial}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="目录命名空间">
                <MonoText copyable>{selectedTask.namespace}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="管理代次 / 执行代次">
                <MonoText>
                  epoch={selectedTask.epoch} / owner_epoch={selectedTask.owner_epoch}
                </MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="请求指纹">
                <MonoText copyable>{selectedTask.fingerprint}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="创建时间">
                {formatMillis(selectedTask.created_at_millis)}
              </Descriptions.Item>
              <Descriptions.Item label="完成时间">
                {formatMillis(selectedTask.completed_at_millis)}
              </Descriptions.Item>
            </Descriptions>

            <div>
              <Typography.Title level={5} style={{ marginBottom: 8 }}>
                请求意图（Request Intent）
              </Typography.Title>
              <pre
                className="tv-mono"
                style={{
                  background: '#f7f9fc',
                  border: '1px solid #e0e7ef',
                  borderRadius: 6,
                  padding: 12,
                  overflowX: 'auto',
                  margin: 0,
                }}
              >
                {JSON.stringify(selectedTask.request, null, 2)}
              </pre>
            </div>

            {selectedTask.execution && (
              <div>
                <Typography.Title level={5} style={{ marginBottom: 8 }}>
                  执行信息（Execution）
                </Typography.Title>
                <pre
                  className="tv-mono"
                  style={{
                    background: '#f7f9fc',
                    border: '1px solid #e0e7ef',
                    borderRadius: 6,
                    padding: 12,
                    overflowX: 'auto',
                    margin: 0,
                  }}
                >
                  {JSON.stringify(selectedTask.execution, null, 2)}
                </pre>
              </div>
            )}

            {selectedTask.progress && (
              <div>
                <Typography.Title level={5} style={{ marginBottom: 8 }}>
                  执行进度（Progress）
                </Typography.Title>
                <pre
                  className="tv-mono"
                  style={{
                    background: '#f7f9fc',
                    border: '1px solid #e0e7ef',
                    borderRadius: 6,
                    padding: 12,
                    overflowX: 'auto',
                    margin: 0,
                  }}
                >
                  {JSON.stringify(selectedTask.progress, null, 2)}
                </pre>
              </div>
            )}

            <div>
              <Typography.Title level={5} style={{ marginBottom: 8 }}>
                终态回执（Receipt / Result）
              </Typography.Title>
              <pre
                className="tv-mono"
                style={{
                  background: '#f7f9fc',
                  border: '1px solid #e0e7ef',
                  borderRadius: 6,
                  padding: 12,
                  overflowX: 'auto',
                  margin: 0,
                }}
              >
                {selectedTask.result ? JSON.stringify(selectedTask.result, null, 2) : 'null'}
              </pre>
            </div>
          </Space>
        )}
      </Drawer>
    </Space>
  );
};

export default TasksPage;
