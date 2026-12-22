import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  Alert,
  Button,
  Card,
  Descriptions,
  Drawer,
  Popconfirm,
  Progress,
  Radio,
  Space,
  Table,
  Tag,
  Tooltip,
  Typography,
  message,
} from 'antd';
import type { ColumnsType } from 'antd/es/table';
import { ExportOutlined, ReloadOutlined } from '@ant-design/icons';
import { ALL_LIBRARIES, useLibraryContext } from '@/context/LibraryContext';
import { useTaskTracker } from '@/context/TaskTrackerContext';
import { MonoText } from '@/components/MonoText';
import { PageHeaderBar } from '@/components/PageHeaderBar';
import { StatusPill } from '@/components/StatusPill';
import type { StatusPillTone } from '@/components/StatusPill';
import { ApiError, formatUserFacingError } from '@/services/http';
import type { PendingIntent } from '@/services/pendingIntents';
import {
  TASK_STATUS_LABELS,
  cancelTask,
  extractReliableProgressPercent,
  extractTaskBlockingReason,
  extractTaskStageText,
  extractTaskTarget,
  getTask,
  getTaskKind,
  getTaskKindLabel,
  isWaitingForSharedIe,
  listTasks,
  sameTaskIdentity,
  taskIdentity,
} from '@/services/tasksApi';
import type { ManagementTask, ManagementTaskStatus } from '@/services/tasksApi';

const PAGE_LIMIT = 100;

type TaskStatusFilter = 'all' | 'queued' | 'running' | 'ended';

const STATUS_META: Record<ManagementTaskStatus, { label: string; tone: StatusPillTone }> = {
  queued: { label: TASK_STATUS_LABELS.queued, tone: 'neutral' },
  running: { label: TASK_STATUS_LABELS.running, tone: 'warning' },
  succeeded: { label: TASK_STATUS_LABELS.succeeded, tone: 'ok' },
  failed: { label: TASK_STATUS_LABELS.failed, tone: 'error' },
  cancelled: { label: TASK_STATUS_LABELS.cancelled, tone: 'neutral' },
};

const STATUS_FILTER_OPTIONS: Array<{ value: TaskStatusFilter; label: string }> = [
  { value: 'all', label: '全部' },
  { value: 'queued', label: '排队中' },
  { value: 'running', label: '执行中' },
  { value: 'ended', label: '已结束' },
];

type CursorPageMap = Record<string, string | undefined>;

function getTaskRowKey(task: ManagementTask): string {
  return taskIdentity(task);
}

function isAbortError(err: unknown): boolean {
  if (err instanceof Error && err.name === 'AbortError') {
    return true;
  }
  return (
    typeof err === 'object' &&
    err !== null &&
    (err as { name?: unknown }).name === 'AbortError'
  );
}

function formatMillis(ms: number | null | undefined): string {
  if (!ms) {
    return '—';
  }
  try {
    return new Date(ms).toLocaleString('zh-CN', { hour12: false });
  } catch {
    return String(ms);
  }
}

function formatIso(iso: string | undefined): string {
  if (!iso) {
    return '—';
  }
  try {
    return new Date(iso).toLocaleString('zh-CN', { hour12: false });
  } catch {
    return iso;
  }
}

function extractTaskFailureReason(task: ManagementTask): string | null {
  if (!task.result || typeof task.result !== 'object') {
    return null;
  }
  const detail = task.result.detail;
  const err = task.result.error;
  if (typeof detail === 'string' && detail.trim().length > 0) {
    return formatUserFacingError(new Error(detail.trim()));
  }
  if (typeof err === 'string' && err.trim().length > 0) {
    return formatUserFacingError(new Error(err.trim()));
  }
  if (task.status === 'failed') {
    return '任务执行失败，请检查设备与介质状态后重试';
  }
  return null;
}

function formatReceiptSummary(task: ManagementTask): string {
  if (!task.result || typeof task.result !== 'object') {
    if (task.status === 'succeeded') {
      return '操作已完成';
    }
    if (task.status === 'cancelled') {
      return '任务已取消';
    }
    if (task.status === 'failed') {
      return '任务执行失败';
    }
    return '暂无结果回执';
  }

  const r = task.result;
  const parts: string[] = [];

  if (typeof r.barcode === 'string') {
    parts.push(`磁带：${r.barcode}`);
  }
  if (typeof r.destination === 'string') {
    const destLabel =
      r.destination === 'ieslot' || r.destination === 'shared_ie'
        ? '本库运维槽位'
        : r.destination === 'homeslot'
          ? '归位存储槽'
          : r.destination;
    parts.push(`目标位置：${destLabel}`);
  }
  if (typeof r.scanned_slots === 'number' || typeof r.observed_tapes === 'number') {
    const segs: string[] = [];
    if (typeof r.scanned_drives === 'number') {
      segs.push(`驱动器 ${r.scanned_drives} 台`);
    }
    if (typeof r.scanned_slots === 'number') {
      segs.push(`存储槽 ${r.scanned_slots} 个`);
    }
    if (typeof r.observed_tapes === 'number') {
      segs.push(`已发现磁带 ${r.observed_tapes} 盘`);
    }
    if (segs.length > 0) {
      parts.push(`盘点结果：${segs.join('，')}`);
    }
  }
  if (r.label_ok === true || r.index_ok === true) {
    parts.push(
      `校验通过（标签${r.label_ok === true ? '正常' : '异常'}，索引${r.index_ok === true ? '正常' : '异常'}）`,
    );
  }
  if (r.reclaimed === true) {
    parts.push('空间回收已完成');
  }
  if (r.cancelled === true) {
    parts.push('任务已在排队阶段取消');
  }
  if (typeof r.detail === 'string' && r.detail.trim().length > 0) {
    parts.push(formatUserFacingError(new Error(r.detail.trim())));
  }

  if (parts.length > 0) {
    return parts.join('；');
  }
  return task.status === 'succeeded' ? '操作已完成' : '已返回执行回执';
}

const TasksPage: React.FC = () => {
  const {
    libraries,
    selectedLibrary,
    isAllLibraries,
    isReadOnly,
    selectedLibrarySerial,
    namespace,
    contextsByLibrary,
    getContextForLibrary,
    openSharedIeDrawer,
    pageRefreshedAt,
  } = useLibraryContext();
  const {
    pendingIntents,
    retryIntent,
    checkIntentStatus,
    dismissIntent,
    observeTask,
    subscribeTaskTerminal,
  } = useTaskTracker();

  const [msgApi, msgContextHolder] = message.useMessage();
  const [tasks, setTasks] = useState<ManagementTask[]>([]);
  const [nextCursors, setNextCursors] = useState<Record<string, string>>({});
  const [cursorStack, setCursorStack] = useState<CursorPageMap[]>([{}]);
  const [statusFilter, setStatusFilter] = useState<TaskStatusFilter>(() =>
    new URLSearchParams(window.location.search).get('status') === 'running' ? 'running' : 'all',
  );
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [failedLibraries, setFailedLibraries] = useState<string[]>([]);
  const [localRefreshedAt, setLocalRefreshedAt] = useState<string | null>(null);
  const [selectedTask, setSelectedTask] = useState<ManagementTask | null>(null);
  const [focusedTaskKey, setFocusedTaskKey] = useState<string | null>(null);
  const [cancellingOp, setCancellingOp] = useState<string | null>(null);
  const [refreshingDetail, setRefreshingDetail] = useState(false);
  const [busyIntentOp, setBusyIntentOp] = useState<string | null>(null);

  const requestSeqRef = useRef(0);
  const abortControllerRef = useRef<AbortController | null>(null);
  const cursorStackRef = useRef(cursorStack);
  cursorStackRef.current = cursorStack;
  const contextsByLibraryRef = useRef(contextsByLibrary);
  contextsByLibraryRef.current = contextsByLibrary;

  const libraryNameBySerial = useMemo(() => {
    const map = new Map<string, string>();
    for (const lib of libraries) {
      map.set(lib.library_serial, lib.name || lib.library_serial);
    }
    return map;
  }, [libraries]);

  const formatLibraryLabel = useCallback(
    (serial: string) => {
      const name = libraryNameBySerial.get(serial);
      if (name && name !== serial) {
        return `${name} (${serial})`;
      }
      return serial;
    },
    [libraryNameBySerial],
  );

  const fetchSingleLibraryPage = useCallback(
    async (serial: string, ns: string, cursor: string | undefined) => {
      abortControllerRef.current?.abort();
      const controller = new AbortController();
      abortControllerRef.current = controller;

      const seq = requestSeqRef.current + 1;
      requestSeqRef.current = seq;
      setLoading(true);
      setError(null);
      setFailedLibraries([]);

      try {
        const res = await listTasks(serial, ns, cursor, PAGE_LIMIT, controller.signal);
        if (requestSeqRef.current !== seq || controller.signal.aborted) {
          return;
        }
        const items = (res.items ?? []).filter((task) => task.library_serial === serial && task.namespace === ns);
        setTasks(items);
        setNextCursors(res.next ? { [serial]: res.next } : {});
        setLocalRefreshedAt(new Date().toISOString());
      } catch (err) {
        if (isAbortError(err) || requestSeqRef.current !== seq || controller.signal.aborted) {
          return;
        }
        setTasks([]);
        setNextCursors({});
        setError(formatUserFacingError(err));
      } finally {
        if (requestSeqRef.current === seq) {
          setLoading(false);
        }
      }
    },
    [],
  );

  const fetchAllLibrariesPage = useCallback(
    async (cursorMap: CursorPageMap) => {
      abortControllerRef.current?.abort();
      const controller = new AbortController();
      abortControllerRef.current = controller;

      const seq = requestSeqRef.current + 1;
      requestSeqRef.current = seq;

      if (libraries.length === 0) {
        setTasks([]);
        setNextCursors({});
        setFailedLibraries([]);
        setError(null);
        setLoading(false);
        return;
      }

      setLoading(true);
      setError(null);
      setFailedLibraries([]);

      const isFirstPage = Object.keys(cursorMap).length === 0;
      const targetLibraries = isFirstPage
        ? libraries
        : libraries.filter((lib) => Boolean(cursorMap[lib.library_serial]));

      const collected = new Map<string, ManagementTask>();
      const nextMap: Record<string, string> = {};
      const failed: string[] = [];

      await Promise.all(
        targetLibraries.map(async (lib) => {
          const serial = lib.library_serial;
          try {
            let ns: string | undefined =
              contextsByLibraryRef.current[serial]?.namespace ?? lib.namespace ?? undefined;
            if (!ns) {
              const ctx = await getContextForLibrary(serial);
              if (requestSeqRef.current !== seq || controller.signal.aborted) {
                return;
              }
              ns = ctx?.namespace ?? undefined;
            }
            if (!ns) {
              failed.push(serial);
              return;
            }
            const res = await listTasks(
              serial,
              ns,
              cursorMap[serial],
              PAGE_LIMIT,
              controller.signal,
            );
            if (requestSeqRef.current !== seq || controller.signal.aborted) {
              return;
            }
            for (const item of res.items ?? []) {
              const normalized: ManagementTask = {
                ...item,
                library_serial: item.library_serial || serial,
              };
              if (normalized.library_serial === serial && normalized.namespace === ns)
                collected.set(getTaskRowKey(normalized), normalized);
            }
            if (res.next) {
              nextMap[serial] = res.next;
            }
          } catch (err) {
            if (isAbortError(err) || requestSeqRef.current !== seq || controller.signal.aborted) {
              return;
            }
            failed.push(serial);
          }
        }),
      );

      if (requestSeqRef.current !== seq || controller.signal.aborted) {
        return;
      }

      const merged = Array.from(collected.values()).sort((a, b) => {
        const aTime = typeof a.created_at_millis === 'number' ? a.created_at_millis : 0;
        const bTime = typeof b.created_at_millis === 'number' ? b.created_at_millis : 0;
        return bTime - aTime;
      });

      setTasks(merged);
      setNextCursors(nextMap);
      setFailedLibraries(failed);
      setLocalRefreshedAt(new Date().toISOString());

      if (failed.length === targetLibraries.length && targetLibraries.length > 0) {
        setError('加载管理任务列表失败，请稍后刷新重试');
      }
      setLoading(false);
    },
    [libraries, getContextForLibrary],
  );

  // Reset cursor stack & discard stale requests whenever scope changes (AC02, AC12)
  useEffect(() => {
    abortControllerRef.current?.abort();
    requestSeqRef.current += 1;
    setCursorStack([{}]);
    setNextCursors({});
    setSelectedTask(null);
    setFocusedTaskKey(null);
    setError(null);
    setFailedLibraries([]);

    if (isAllLibraries) {
      void fetchAllLibrariesPage({});
    } else if (selectedLibrarySerial && namespace) {
      void fetchSingleLibraryPage(selectedLibrarySerial, namespace, undefined);
    } else {
      setTasks([]);
    }

    return () => {
      abortControllerRef.current?.abort();
    };
  }, [
    isAllLibraries,
    selectedLibrarySerial,
    namespace,
    fetchAllLibrariesPage,
    fetchSingleLibraryPage,
  ]);

  // Auto-refresh current page when a tracked background task reaches terminal state
  useEffect(() => {
    return subscribeTaskTerminal((task) => {
      const currentCursorMap = cursorStackRef.current[cursorStackRef.current.length - 1] ?? {};
      if (isAllLibraries) {
        void fetchAllLibrariesPage(currentCursorMap);
      } else if (
        selectedLibrarySerial &&
        namespace &&
        task.library_serial === selectedLibrarySerial
      ) {
        void fetchSingleLibraryPage(
          selectedLibrarySerial,
          namespace,
          currentCursorMap[selectedLibrarySerial],
        );
      }
    });
  }, [
    isAllLibraries,
    selectedLibrarySerial,
    namespace,
    fetchAllLibrariesPage,
    fetchSingleLibraryPage,
    subscribeTaskTerminal,
  ]);

  const handleRefresh = useCallback(() => {
    const currentCursorMap = cursorStack[cursorStack.length - 1] ?? {};
    if (isAllLibraries) {
      void fetchAllLibrariesPage(currentCursorMap);
    } else if (selectedLibrarySerial && namespace) {
      void fetchSingleLibraryPage(
        selectedLibrarySerial,
        namespace,
        currentCursorMap[selectedLibrarySerial],
      );
    }
  }, [
    isAllLibraries,
    selectedLibrarySerial,
    namespace,
    cursorStack,
    fetchAllLibrariesPage,
    fetchSingleLibraryPage,
  ]);

  const hasNextPage = Object.keys(nextCursors).length > 0;

  const handleNextPage = useCallback(() => {
    if (!hasNextPage) {
      return;
    }
    const nextMap: CursorPageMap = { ...nextCursors };
    const nextStack = [...cursorStack, nextMap];
    setCursorStack(nextStack);
    if (isAllLibraries) {
      void fetchAllLibrariesPage(nextMap);
    } else if (selectedLibrarySerial && namespace) {
      void fetchSingleLibraryPage(
        selectedLibrarySerial,
        namespace,
        nextMap[selectedLibrarySerial],
      );
    }
  }, [
    hasNextPage,
    nextCursors,
    cursorStack,
    isAllLibraries,
    selectedLibrarySerial,
    namespace,
    fetchAllLibrariesPage,
    fetchSingleLibraryPage,
  ]);

  const handlePrevPage = useCallback(() => {
    if (cursorStack.length <= 1) {
      return;
    }
    const nextStack = cursorStack.slice(0, -1);
    const prevMap = nextStack[nextStack.length - 1] ?? {};
    setCursorStack(nextStack);
    if (isAllLibraries) {
      void fetchAllLibrariesPage(prevMap);
    } else if (selectedLibrarySerial && namespace) {
      void fetchSingleLibraryPage(
        selectedLibrarySerial,
        namespace,
        prevMap[selectedLibrarySerial],
      );
    }
  }, [
    cursorStack,
    isAllLibraries,
    selectedLibrarySerial,
    namespace,
    fetchAllLibrariesPage,
    fetchSingleLibraryPage,
  ]);

  useEffect(() => {
    tasks.forEach(observeTask);
  }, [tasks, observeTask]);

  const applyUpdatedTask = useCallback((updated: ManagementTask) => {
    observeTask(updated);
    const updatedKey = getTaskRowKey(updated);
    setTasks((prev) =>
      prev.map((item) => (getTaskRowKey(item) === updatedKey ? updated : item)),
    );
    setSelectedTask((prev) => (prev && getTaskRowKey(prev) === updatedKey ? updated : prev));
  }, [observeTask]);

  // AC11: Cancel queued task; on race/conflict (e.g. 409 already running), re-query original task
  const handleCancelTask = useCallback(
    async (task: ManagementTask) => {
      if (isReadOnly || task.status !== 'queued') {
        return;
      }
      const targetSerial = task.library_serial || selectedLibrarySerial;
      const targetNs =
        task.namespace ||
        contextsByLibraryRef.current[targetSerial ?? '']?.namespace ||
        namespace;
      if (!targetSerial || !targetNs) {
        return;
      }

      const matchesTask = (row: ManagementTask) => sameTaskIdentity(row, {
        library_serial: targetSerial, namespace: targetNs, epoch: task.epoch, operation: task.operation,
      });
      setCancellingOp(task.operation);
      try {
        const updated = await cancelTask(targetSerial, targetNs, task.epoch, task.operation);
        if (!matchesTask(updated)) throw Error('取消回执与原任务不符');
        applyUpdatedTask(updated);
        if (updated.status === 'cancelled') msgApi.success('任务已取消');
        else msgApi.warning(`任务状态为${TASK_STATUS_LABELS[updated.status]}，未确认取消`);
      } catch (err) {
        if (!(err instanceof ApiError) || [400, 409].includes(err.status) || err.isNetworkError || err.status >= 500) {
          try {
            const refreshed = await getTask(
              targetSerial,
              targetNs,
              task.epoch,
              task.operation,
              { silent: true },
            );
            if (!matchesTask(refreshed)) throw Error('查询回执与原任务不符');
            applyUpdatedTask(refreshed);
            if (refreshed.status === 'cancelled') {
              msgApi.success('任务已取消');
              return;
            }
            if (refreshed.status === 'running') {
              msgApi.warning('任务已进入执行中，无法取消，已刷新为最新状态');
            } else if (refreshed.status === 'succeeded') {
              msgApi.info('任务已完成，无法取消，已刷新为最新状态');
            } else if (refreshed.status === 'failed') {
              msgApi.warning('任务已结束（失败），无法取消，已刷新为最新状态');
            } else {
              msgApi.warning('当前任务状态已变更，无法取消，已刷新为最新状态');
            }
          } catch {
            msgApi.error(`取消任务失败：${formatUserFacingError(err)}`);
          }
        } else {
          msgApi.error(`取消任务失败：${formatUserFacingError(err)}`);
        }
      } finally {
        setCancellingOp(null);
      }
    },
    [selectedLibrarySerial, namespace, applyUpdatedTask, msgApi, isReadOnly],
  );

  const handleRefreshSingleTask = useCallback(
    async (task: ManagementTask) => {
      const targetSerial = task.library_serial || selectedLibrarySerial;
      const targetNs =
        task.namespace ||
        contextsByLibraryRef.current[targetSerial ?? '']?.namespace ||
        namespace;
      if (!targetSerial || !targetNs) {
        return;
      }
      setRefreshingDetail(true);
      try {
        const refreshed = await getTask(targetSerial, targetNs, task.epoch, task.operation, {
          silent: true,
        });
        applyUpdatedTask(refreshed);
      } catch (err) {
        msgApi.error(`刷新任务状态失败：${formatUserFacingError(err)}`);
      } finally {
        setRefreshingDetail(false);
      }
    },
    [selectedLibrarySerial, namespace, applyUpdatedTask, msgApi],
  );

  // AC14: Open shared I/E drawer for waiting task and preserve focus & detail state on return
  const handleOpenSharedIeForTask = useCallback(
    (task: ManagementTask) => {
      const rowKey = getTaskRowKey(task);
      setFocusedTaskKey(rowKey);
      openSharedIeDrawer(task.library_serial, {
        label: '原任务',
        source: 'tasks',
        taskId: task.operation,
        onReturn: () => {
          setFocusedTaskKey(rowKey);
        },
      });
    },
    [openSharedIeDrawer],
  );

  const handleCheckIntent = useCallback(
    async (intent: PendingIntent) => {
      setBusyIntentOp(intent.operation);
      try {
        const res = await checkIntentStatus(intent);
        if (res.state === 'terminal') {
          msgApi.success('已确认原任务到达终态，列表已刷新');
          if (res.task) {
            setSelectedTask(res.task);
          }
          handleRefresh();
        } else if (res.state === 'active') {
          msgApi.info('原任务仍在执行中，可查看任务详情');
          if (res.task) {
            setSelectedTask(res.task);
          }
          handleRefresh();
        } else if (res.state === 'not_found') {
          msgApi.warning('未找到原任务记录，可按原操作重试或移除');
        } else if (res.state === 'no_status_endpoint') {
          msgApi.warning('当前操作无法单独查询状态，请按原操作重试');
        } else {
          msgApi.error(`暂时无法确认结果：${formatUserFacingError(res.error)}`);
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
          msgApi.success('已按原操作重新提交');
          handleRefresh();
        } else {
          msgApi.warning('暂时无法确认结果，请稍后查看原任务');
        }
      } catch (err) {
        msgApi.error(`按原操作重试未受理：${formatUserFacingError(err)}`);
      } finally {
        setBusyIntentOp(null);
      }
    },
    [retryIntent, handleRefresh, msgApi],
  );

  const filteredTasks = useMemo(() => {
    if (statusFilter === 'all') {
      return tasks;
    }
    if (statusFilter === 'ended') {
      return tasks.filter(
        (task) =>
          task.status === 'succeeded' ||
          task.status === 'failed' ||
          task.status === 'cancelled',
      );
    }
    return tasks.filter((task) => task.status === statusFilter);
  }, [tasks, statusFilter]);

  const partialFailureText = useMemo(() => {
    if (!isAllLibraries || failedLibraries.length === 0 || libraries.length === 0) {
      return null;
    }
    const loaded = libraries.length - failedLibraries.length;
    if (loaded <= 0) {
      return null;
    }
    return `已获取 ${loaded}/${libraries.length} 座带库，列表仅含已加载的带库（未加载：${failedLibraries.map(formatLibraryLabel).join('、')}）`;
  }, [isAllLibraries, failedLibraries, libraries.length, formatLibraryLabel]);

  const pendingColumns: ColumnsType<PendingIntent> = [
    {
      title: '任务类型',
      dataIndex: 'kind',
      key: 'kind',
      width: 130,
      render: (kind: string) => getTaskKindLabel(kind),
    },
    {
      title: '操作摘要',
      dataIndex: 'summary',
      key: 'summary',
    },
    {
      title: '物理库',
      dataIndex: 'librarySerial',
      key: 'librarySerial',
      width: 160,
      render: (serial: string) => (
        <Space size={4}>
          <span>{formatLibraryLabel(serial)}</span>
          {selectedLibrary === serial && <Tag color="geekblue">当前</Tag>}
        </Space>
      ),
    },
    {
      title: '任务编号',
      dataIndex: 'operation',
      key: 'operation',
      render: (op: string) => <MonoText copyable>{op}</MonoText>,
    },
    {
      title: '状态',
      dataIndex: 'status',
      key: 'status',
      width: 120,
      render: (_, intent) => <StatusPill tone="warning">
        {intent.status === 'accepted' ? '已受理' : intent.status === 'in_flight' ? '提交待核对' : '结果待确认'}
      </StatusPill>,
    },
    {
      title: '提交时间',
      dataIndex: 'createdAt',
      key: 'createdAt',
      width: 170,
      render: (iso: string) => formatIso(iso),
    },
    {
      title: '操作',
      key: 'actions',
      width: 260,
      render: (_, intent) => {
        const busy = busyIntentOp === intent.operation;
        return (
          <Space size={6} wrap>
            <Button size="small" loading={busy} onClick={() => void handleCheckIntent(intent)}>
              查看原任务
            </Button>
            <Button
              size="small"
              type="primary"
              loading={busy}
              disabled={isReadOnly || intent.status === 'accepted'}
              onClick={() => void handleRetryIntent(intent)}
            >
              按原操作重试
            </Button>
            {intent.status === 'result_unknown' && intent.serverNotFound ? (
              <Popconfirm
                title="确认移除该待确认记录？"
                description="服务端已确认未受理该操作，移除后本地不再保留。"
                okText="确认移除"
                cancelText="取消"
                onConfirm={() => {
                  dismissIntent(intent.operation);
                  msgApi.info('已移除待确认记录');
                }}
              >
                <Button size="small" danger disabled={busy}>
                  移除
                </Button>
              </Popconfirm>
            ) : (
              <Tooltip title="仅在确认服务端未受理后允许移除">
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
      title: '任务类型',
      key: 'kind',
      width: 130,
      render: (_, task) => getTaskKindLabel(getTaskKind(task)),
    },
    {
      title: '对象',
      key: 'target',
      width: 150,
      render: (_, task) => <MonoText>{extractTaskTarget(task)}</MonoText>,
    },
    {
      title: '物理库',
      dataIndex: 'library_serial',
      key: 'library_serial',
      width: 160,
      render: (serial: string) => formatLibraryLabel(serial),
    },
    {
      title: '状态',
      dataIndex: 'status',
      key: 'status',
      width: 105,
      render: (status: ManagementTaskStatus) => {
        const meta = STATUS_META[status] ?? { label: status, tone: 'neutral' as StatusPillTone };
        return <StatusPill tone={meta.tone}>{meta.label}</StatusPill>;
      },
    },
    {
      title: '阶段或进度',
      key: 'stage_or_progress',
      width: 240,
      render: (_, task) => {
        const percent = extractReliableProgressPercent(task);
        const stageText = extractTaskStageText(task);
        const blockingReason = extractTaskBlockingReason(task);
        return (
          <Space direction="vertical" size={2} style={{ width: '100%' }}>
            {percent !== null ? (
              <Progress percent={percent} size="small" style={{ margin: 0, maxWidth: 180 }} />
            ) : (
              <span>{stageText}</span>
            )}
            {blockingReason && (
              <Typography.Text type="warning" style={{ fontSize: 12 }}>
                {blockingReason}
              </Typography.Text>
            )}
          </Space>
        );
      },
    },
    {
      title: '提交时间',
      dataIndex: 'created_at_millis',
      key: 'created_at_millis',
      width: 175,
      render: (ms: number) => formatMillis(ms),
    },
    {
      title: '操作',
      key: 'actions',
      width: 220,
      render: (_, task) => {
        const waitingSharedIe = isWaitingForSharedIe(task);
        return (
          <Space size={6} wrap>
            <Button
              size="small"
              type="link"
              style={{ paddingInline: 4 }}
              onClick={() => {
                setSelectedTask(task);
                setFocusedTaskKey(getTaskRowKey(task));
              }}
            >
              详情
            </Button>
            {!isReadOnly && task.status === 'queued' && (
              <Button
                size="small"
                danger
                loading={cancellingOp === task.operation}
                onClick={() => void handleCancelTask(task)}
              >
                取消
              </Button>
            )}
            {waitingSharedIe && (
              <Button
                size="small"
                icon={<ExportOutlined />}
                onClick={() => handleOpenSharedIeForTask(task)}
              >
                查看运维槽位
              </Button>
            )}
          </Space>
        );
      },
    },
  ];

  const selectedFailureReason = selectedTask ? extractTaskFailureReason(selectedTask) : null;
  const selectedBlockingReason = selectedTask ? extractTaskBlockingReason(selectedTask) : null;
  const selectedWaitingSharedIe = selectedTask ? isWaitingForSharedIe(selectedTask) : false;
  const selectedProgressPercent = selectedTask
    ? extractReliableProgressPercent(selectedTask)
    : null;

  return (
    <Space direction="vertical" size={16} style={{ width: '100%' }}>
      {msgContextHolder}

      <PageHeaderBar
        title="任务中心"
        breadcrumbs={[{ title: '任务中心' }]}
        subtitle="查看管理任务的排队、执行进度、受阻原因与最终结果"
        pageRefreshedAt={localRefreshedAt ?? pageRefreshedAt}
        onRefresh={handleRefresh}
        refreshing={loading}
      />

      {pendingIntents.length > 0 && (
        <Card
          style={{ borderColor: '#ffd591', borderRadius: 6 }}
          title="结果待确认"
          extra={
            <Typography.Text type="secondary">
              共 {pendingIntents.length} 条本地待确认操作
            </Typography.Text>
          }
        >
          <Alert
            type="warning"
            showIcon
            style={{ marginBottom: 12 }}
            message="暂时无法确认结果，请查看原任务"
            description="以下操作提交后尚未收到明确回执。请先查看原任务状态，或按原操作重试，避免重复发起新请求。"
          />
          <Table<PendingIntent>
            rowKey="operation"
            size="small"
            pagination={false}
            columns={pendingColumns}
            dataSource={pendingIntents}
          />
        </Card>
      )}

      <Card
        style={{ borderColor: '#e0e7ef', borderRadius: 6 }}
        title="任务列表"
        extra={
          <Radio.Group
            aria-label="按任务状态筛选"
            optionType="button"
            buttonStyle="solid"
            size="small"
            value={statusFilter}
            onChange={(e) => setStatusFilter(e.target.value as TaskStatusFilter)}
            options={STATUS_FILTER_OPTIONS}
          />
        }
      >
        {partialFailureText && (
          <Alert
            type="warning"
            showIcon
            style={{ marginBottom: 12 }}
            message={partialFailureText}
            action={
              <Button size="small" onClick={handleRefresh}>
                重新加载
              </Button>
            }
          />
        )}

        {error && (
          <Alert
            type="error"
            showIcon
            style={{ marginBottom: 12 }}
            message="加载任务列表失败"
            description={error}
          />
        )}

        <Table<ManagementTask>
          rowKey={getTaskRowKey}
          loading={loading}
          columns={taskColumns}
          dataSource={filteredTasks}
          pagination={false}
          locale={{
            emptyText: isAllLibraries ? '当前暂无管理任务' : '当前物理带库暂无管理任务',
          }}
          onRow={(record) => {
            const isFocused = focusedTaskKey === getTaskRowKey(record);
            return {
              'data-focused-task': isFocused ? 'true' : undefined,
              style: isFocused ? { backgroundColor: '#e6f4ff' } : undefined,
            } as React.HTMLAttributes<HTMLTableRowElement>;
          }}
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
            第 {cursorStack.length} 页 · 已加载 {filteredTasks.length} 条
            {selectedLibrary === ALL_LIBRARIES ? '（跨库按提交时间汇总）' : ''}
          </Typography.Text>
          <Space>
            <Button disabled={cursorStack.length <= 1 || loading} onClick={handlePrevPage}>
              上一页
            </Button>
            <Button disabled={!hasNextPage || loading} onClick={handleNextPage}>
              下一页
            </Button>
          </Space>
        </div>
      </Card>

      <Drawer
        title="任务详情"
        placement="right"
        width={560}
        open={Boolean(selectedTask)}
        onClose={() => setSelectedTask(null)}
        destroyOnHidden
        extra={
          selectedTask && (
            <Space>
              <Button
                size="small"
                icon={<ReloadOutlined />}
                loading={refreshingDetail}
                onClick={() => void handleRefreshSingleTask(selectedTask)}
              >
                刷新状态
              </Button>
              {selectedWaitingSharedIe && (
                <Button
                  size="small"
                  type="primary"
                  icon={<ExportOutlined />}
                  onClick={() => handleOpenSharedIeForTask(selectedTask)}
                >
                  查看运维槽位
                </Button>
              )}
              {selectedTask.status === 'queued' && (
                <Button
                  size="small"
                  danger
                  disabled={isReadOnly}
                  loading={cancellingOp === selectedTask.operation}
                  onClick={() => void handleCancelTask(selectedTask)}
                >
                  取消任务
                </Button>
              )}
            </Space>
          )
        }
      >
        {selectedTask && (
          <Space direction="vertical" size={16} style={{ width: '100%' }}>
            {selectedBlockingReason && (
              <Alert
                type="warning"
                showIcon
                message="任务受阻等待中"
                description={selectedBlockingReason}
                action={
                  selectedWaitingSharedIe ? (
                    <Button
                      size="small"
                      type="primary"
                      onClick={() => handleOpenSharedIeForTask(selectedTask)}
                    >
                      查看运维槽位
                    </Button>
                  ) : undefined
                }
              />
            )}

            {selectedFailureReason && (
              <Alert
                type="error"
                showIcon
                message="任务执行失败"
                description={selectedFailureReason}
              />
            )}

            <Descriptions bordered size="small" column={1}>
              <Descriptions.Item label="任务编号">
                <MonoText copyable>{selectedTask.operation}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="任务类型">
                {getTaskKindLabel(getTaskKind(selectedTask))}
              </Descriptions.Item>
              <Descriptions.Item label="目标对象">
                <MonoText>{extractTaskTarget(selectedTask)}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="物理带库">
                {formatLibraryLabel(selectedTask.library_serial)}
              </Descriptions.Item>
              <Descriptions.Item label="状态">
                <StatusPill tone={STATUS_META[selectedTask.status]?.tone ?? 'neutral'}>
                  {STATUS_META[selectedTask.status]?.label ?? selectedTask.status}
                </StatusPill>
              </Descriptions.Item>
              <Descriptions.Item label="阶段或进度">
                {selectedProgressPercent !== null ? (
                  <Progress
                    percent={selectedProgressPercent}
                    size="small"
                    style={{ margin: 0, maxWidth: 240 }}
                  />
                ) : (
                  extractTaskStageText(selectedTask)
                )}
              </Descriptions.Item>
              <Descriptions.Item label="提交时间">
                {formatMillis(selectedTask.created_at_millis)}
              </Descriptions.Item>
              <Descriptions.Item label="完成时间">
                {formatMillis(selectedTask.completed_at_millis)}
              </Descriptions.Item>
              {selectedBlockingReason && (
                <Descriptions.Item label="阻塞原因">{selectedBlockingReason}</Descriptions.Item>
              )}
              <Descriptions.Item label="结果回执">
                {formatReceiptSummary(selectedTask)}
              </Descriptions.Item>
            </Descriptions>
          </Space>
        )}
      </Drawer>
    </Space>
  );
};

export default TasksPage;
