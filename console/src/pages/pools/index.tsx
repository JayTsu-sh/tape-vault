import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  Alert,
  Button,
  Card,
  Checkbox,
  Descriptions,
  Divider,
  Drawer,
  Form,
  Input,
  InputNumber,
  Select,
  Space,
  Switch,
  Table,
  Tag,
  Typography,
  message,
} from 'antd';
import type { ColumnsType } from 'antd/es/table';
import { PlusOutlined, ReloadOutlined, SearchOutlined } from '@ant-design/icons';
import { DestructiveConfirmModal } from '@/components/DestructiveConfirmModal';
import { MonoText } from '@/components/MonoText';
import { StatusPill } from '@/components/StatusPill';
import type { StatusPillTone } from '@/components/StatusPill';
import { useLibraryContext } from '@/context/LibraryContext';
import { useTaskTracker } from '@/context/TaskTrackerContext';
import { ApiError, formatApiError } from '@/services/http';
import {
  DEFAULT_POOL_POLICY,
  buildDeletePoolRequest,
  buildUpdatePoolRequest,
  getPool,
  getPoolCreateStatus,
  isPoolCreateStatusResponse,
  isTerminalPoolCreateStatus,
  listLogicalLibraryOptions,
  listPoolTapesSummary,
  listPools,
  previewCreatePool,
} from '@/services/poolsApi';
import type {
  CreatePoolPayload,
  CreatePoolResponse,
  LogicalLibraryOption,
  PoolCreatePreviewResponse,
  PoolCreatePreviewTape,
  PoolCreateStatus,
  PoolCreateStatusResponse,
  PoolPatch,
  PoolRecord,
  PoolTapeSummaryItem,
} from '@/services/poolsApi';
import { generateOperationUuid } from '@/services/tasksApi';
import type { ManagementTask } from '@/services/tasksApi';

const PAGE_LIMIT = 100;
const POOL_CREATE_POLL_INTERVAL_MS = 3000;
const MAX_POOL_CREATE_POLL_FAILURES = 5;
const MAX_POOL_CREATE_POLL_BACKOFF_MS = 30000;

function isPermanentPollError(err: unknown): boolean {
  return (
    err instanceof ApiError &&
    (err.status === 400 || err.status === 404 || err.status === 405 || err.status === 409)
  );
}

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

function parseBarcodes(raw: string): string[] {
  const seen = new Set<string>();
  const result: string[] = [];
  raw
    .split(/[\s,，;；]+/)
    .map((item) => item.trim())
    .filter((item) => item.length > 0)
    .forEach((barcode) => {
      if (!seen.has(barcode)) {
        seen.add(barcode);
        result.push(barcode);
      }
    });
  return result;
}

function getPoolCreateStatusMeta(status: PoolCreateStatus | string): {
  label: string;
  tone: StatusPillTone;
} {
  switch (status) {
    case 'queued':
      return { label: '建池排队中', tone: 'neutral' };
    case 'running':
      return { label: '建池执行中', tone: 'warning' };
    case 'succeeded':
      return { label: '建池已完成', tone: 'ok' };
    case 'blocked':
      return { label: '建池受阻', tone: 'error' };
    case 'failed':
      return { label: '建池失败', tone: 'error' };
    case 'cancelled':
      return { label: '建池已取消', tone: 'neutral' };
    default:
      return { label: status, tone: 'neutral' };
  }
}

function getTapeStatusTone(status?: string | null): StatusPillTone {
  switch (status) {
    case 'ok':
    case 'eligible':
    case 'succeeded':
      return 'ok';
    case 'warning':
    case 'degraded':
    case 'running':
      return 'warning';
    case 'error':
    case 'blocked':
    case 'failed':
      return 'error';
    default:
      return 'neutral';
  }
}

function extractTaskResultError(task: ManagementTask): string | null {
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
  return null;
}

const PoolsPage: React.FC = () => {
  const { selectedLibrary, namespace, epoch, isReadOnly } = useLibraryContext();
  const { submitManagedMutation, subscribeTaskTerminal } = useTaskTracker();
  const [msgApi, msgContextHolder] = message.useMessage();

  // Logical library options & active filter
  const [logicalLibraries, setLogicalLibraries] = useState<LogicalLibraryOption[]>([]);
  const [selectedLogicalLibrary, setSelectedLogicalLibrary] = useState<string | undefined>(
    undefined,
  );

  // Pool list & cursor pagination
  const [pools, setPools] = useState<PoolRecord[]>([]);
  const [nextCursor, setNextCursor] = useState<string | null>(null);
  const [cursorStack, setCursorStack] = useState<(string | undefined)[]>([undefined]);
  const [searchText, setSearchText] = useState('');
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);

  // Detail drawer state
  const [detailOpen, setDetailOpen] = useState(false);
  const [detailPool, setDetailPool] = useState<PoolRecord | null>(null);
  const [detailLoading, setDetailLoading] = useState(false);
  const [detailError, setDetailError] = useState<string | null>(null);
  const [detailTapes, setDetailTapes] = useState<PoolTapeSummaryItem[]>([]);
  const [detailTapesLoading, setDetailTapesLoading] = useState(false);
  const [detailTapesError, setDetailTapesError] = useState<string | null>(null);

  // Create pool drawer state
  const [createOpen, setCreateOpen] = useState(false);
  const [createName, setCreateName] = useState('');
  const [createFileLimit, setCreateFileLimit] = useState<number>(1000000);
  const [createMediaRestriction, setCreateMediaRestriction] = useState<string>(
    DEFAULT_POOL_POLICY.media_restriction,
  );
  const [createMountLimit, setCreateMountLimit] = useState<number>(
    DEFAULT_POOL_POLICY.mount_limit,
  );
  const [createLowSpaceEnabled, setCreateLowSpaceEnabled] = useState<boolean>(
    DEFAULT_POOL_POLICY.low_space_warning_enabled,
  );
  const [createLowSpaceThreshold, setCreateLowSpaceThreshold] = useState<number>(
    DEFAULT_POOL_POLICY.low_space_warning_threshold,
  );
  const [createNoSpaceEnabled, setCreateNoSpaceEnabled] = useState<boolean>(
    DEFAULT_POOL_POLICY.no_space_warning_enabled,
  );
  const [createTapesText, setCreateTapesText] = useState('');
  const [createConfirmFormat, setCreateConfirmFormat] = useState(false);
  const [previewLoading, setPreviewLoading] = useState(false);
  const [previewResult, setPreviewResult] = useState<PoolCreatePreviewResponse | null>(null);
  const [previewError, setPreviewError] = useState<string | null>(null);
  const [createSubmitting, setCreateSubmitting] = useState(false);
  const [createError, setCreateError] = useState<string | null>(null);
  const [pendingFormatPayload, setPendingFormatPayload] = useState<CreatePoolPayload | null>(null);

  // Active tape-backed pool creation tracker
  const [activeCreation, setActiveCreation] = useState<PoolCreateStatusResponse | null>(null);
  const [creationRefreshing, setCreationRefreshing] = useState(false);
  const [creationPollStopped, setCreationPollStopped] = useState(false);
  const [creationPollWarning, setCreationPollWarning] = useState<string | null>(null);
  const creationPollFailuresRef = useRef(0);

  // Pool creation UUID lookup drawer state (US 28)
  const [lookupOpen, setLookupOpen] = useState(false);
  const [lookupUuid, setLookupUuid] = useState('');
  const [lookupLoading, setLookupLoading] = useState(false);
  const [lookupError, setLookupError] = useState<string | null>(null);
  const [lookupResult, setLookupResult] = useState<PoolCreateStatusResponse | null>(null);

  // Edit pool policy drawer state
  const [editingPool, setEditingPool] = useState<PoolRecord | null>(null);
  const [editName, setEditName] = useState('');
  const [editFileLimit, setEditFileLimit] = useState<number>(1000000);
  const [editMediaRestriction, setEditMediaRestriction] = useState('none');
  const [editMountLimit, setEditMountLimit] = useState<number>(0);
  const [editLowSpaceEnabled, setEditLowSpaceEnabled] = useState(true);
  const [editLowSpaceThreshold, setEditLowSpaceThreshold] = useState<number>(0);
  const [editNoSpaceEnabled, setEditNoSpaceEnabled] = useState(true);
  const [editSubmitting, setEditSubmitting] = useState(false);
  const [editError, setEditError] = useState<string | null>(null);

  // Delete pool modal state
  const [deletingPool, setDeletingPool] = useState<PoolRecord | null>(null);
  const [deleteSubmitting, setDeleteSubmitting] = useState(false);

  const currentCursor = cursorStack[cursorStack.length - 1];
  const fetchSeqRef = useRef(0);

  const loadPools = useCallback(
    async (cursor?: string, llOverride?: string | null) => {
      if (!selectedLibrary || !namespace) {
        setPools([]);
        setNextCursor(null);
        return;
      }
      const ll = llOverride === null ? undefined : (llOverride ?? selectedLogicalLibrary);
      const seq = ++fetchSeqRef.current;
      setLoading(true);
      setError(null);
      try {
        const res = await listPools(selectedLibrary, namespace, {
          logicalLibrary: ll,
          after: cursor,
          limit: PAGE_LIMIT,
        });
        if (seq !== fetchSeqRef.current) {
          return;
        }
        setPools(res.items ?? []);
        setNextCursor(res.next ?? null);
      } catch (err) {
        if (seq !== fetchSeqRef.current) {
          return;
        }
        setError(formatApiError(err));
      } finally {
        if (seq === fetchSeqRef.current) {
          setLoading(false);
        }
      }
    },
    [namespace, selectedLibrary, selectedLogicalLibrary],
  );

  // Reset scope and pagination when physical library or namespace changes
  useEffect(() => {
    setSelectedLogicalLibrary(undefined);
    setCursorStack([undefined]);
    setNextCursor(null);
    setSearchText('');
    setActionError(null);
    setDetailOpen(false);
    setDetailPool(null);
    setActiveCreation(null);
    setCreationPollStopped(false);
    setCreationPollWarning(null);
    creationPollFailuresRef.current = 0;

    if (!selectedLibrary || !namespace) {
      setLogicalLibraries([]);
      setPools([]);
      return;
    }

    let cancelled = false;
    void listLogicalLibraryOptions(selectedLibrary, namespace)
      .then((items) => {
        if (!cancelled) {
          setLogicalLibraries(items);
        }
      })
      .catch(() => {
        if (!cancelled) {
          setLogicalLibraries([]);
        }
      });

    void loadPools(undefined, null);

    return () => {
      cancelled = true;
    };
  }, [selectedLibrary, namespace]);

  // Subscribe to management task completions (pool policy edit / pool delete)
  useEffect(() => {
    return subscribeTaskTerminal((task) => {
      if (task.library_serial !== selectedLibrary) {
        return;
      }
      const kind = task.request?.change?.kind;
      if (kind !== 'pool' && kind !== 'pool-delete') {
        return;
      }
      if (task.status === 'succeeded') {
        void loadPools(currentCursor);
      } else if (task.status === 'failed' && kind === 'pool-delete') {
        const reason = extractTaskResultError(task);
        if (reason) {
          setActionError(`删除存储池失败：${reason}`);
        }
      }
    });
  }, [currentCursor, loadPools, selectedLibrary, subscribeTaskTerminal]);

  // Poll active tape-backed pool creation status with bounded retries & backoff
  const refreshCreationStatus = useCallback(
    async (silent = false): Promise<'ok' | 'stop' | 'retry'> => {
      if (!activeCreation || !selectedLibrary || !namespace) {
        return 'stop';
      }
      if (!silent) {
        setCreationRefreshing(true);
        setCreationPollStopped(false);
        setCreationPollWarning(null);
        creationPollFailuresRef.current = 0;
      }
      try {
        const updated = await getPoolCreateStatus(
          selectedLibrary,
          namespace,
          activeCreation.id,
          activeCreation.logical_library ?? selectedLogicalLibrary,
          { silent },
        );
        creationPollFailuresRef.current = 0;
        setCreationPollWarning(null);
        setActiveCreation(updated);
        if (updated.status === 'succeeded') {
          void loadPools(currentCursor);
        }
        return isTerminalPoolCreateStatus(updated.status) ? 'stop' : 'ok';
      } catch (err) {
        if (!silent) {
          msgApi.error(`查询建池状态失败：${formatApiError(err)}`);
          return 'retry';
        }
        if (isPermanentPollError(err)) {
          setCreationPollStopped(true);
          setCreationPollWarning(`建池进度轮询已停止（服务端返回不可恢复错误）：${formatApiError(err)}`);
          return 'stop';
        }
        creationPollFailuresRef.current += 1;
        if (creationPollFailuresRef.current >= MAX_POOL_CREATE_POLL_FAILURES) {
          setCreationPollStopped(true);
          setCreationPollWarning(
            `建池进度轮询连续失败 ${creationPollFailuresRef.current} 次，已暂停自动刷新（${formatApiError(err)}）。请稍后点击「刷新建池状态」手动核对。`,
          );
          return 'stop';
        }
        return 'retry';
      } finally {
        if (!silent) {
          setCreationRefreshing(false);
        }
      }
    },
    [
      activeCreation,
      currentCursor,
      loadPools,
      msgApi,
      namespace,
      selectedLibrary,
      selectedLogicalLibrary,
    ],
  );

  useEffect(() => {
    if (
      !activeCreation ||
      isTerminalPoolCreateStatus(activeCreation.status) ||
      creationPollStopped
    ) {
      return undefined;
    }
    let disposed = false;
    let timerId: number | undefined;

    const scheduleNext = (delayMs: number) => {
      timerId = window.setTimeout(() => {
        void refreshCreationStatus(true).then((outcome) => {
          if (disposed || outcome === 'stop') {
            return;
          }
          const nextDelay =
            outcome === 'retry'
              ? Math.min(
                  POOL_CREATE_POLL_INTERVAL_MS * 2 ** creationPollFailuresRef.current,
                  MAX_POOL_CREATE_POLL_BACKOFF_MS,
                )
              : POOL_CREATE_POLL_INTERVAL_MS;
          scheduleNext(nextDelay);
        });
      }, delayMs);
    };

    scheduleNext(POOL_CREATE_POLL_INTERVAL_MS);

    return () => {
      disposed = true;
      if (timerId !== undefined) {
        window.clearTimeout(timerId);
      }
    };
  }, [activeCreation, creationPollStopped, refreshCreationStatus]);

  const handleLookupPoolCreate = async () => {
    if (!selectedLibrary || !namespace) {
      setLookupError('请先选择有效的物理带库');
      return;
    }
    const trimmed = lookupUuid.trim();
    if (!trimmed) {
      setLookupError('请输入建池 UUID');
      return;
    }
    setLookupLoading(true);
    setLookupError(null);
    try {
      const res = await getPoolCreateStatus(
        selectedLibrary,
        namespace,
        trimmed,
        selectedLogicalLibrary,
      );
      setLookupResult(res);
      creationPollFailuresRef.current = 0;
      setCreationPollStopped(false);
      setCreationPollWarning(null);
      setActiveCreation(res);
      if (res.status === 'succeeded') {
        void loadPools(currentCursor);
      }
    } catch (err) {
      setLookupResult(null);
      setLookupError(formatApiError(err));
    } finally {
      setLookupLoading(false);
    }
  };

  const handleLogicalLibraryChange = (value?: string) => {
    const nextLL = value || undefined;
    setSelectedLogicalLibrary(nextLL);
    setCursorStack([undefined]);
    setNextCursor(null);
    void loadPools(undefined, nextLL ?? null);
  };

  const handleNextPage = () => {
    if (!nextCursor) {
      return;
    }
    setCursorStack((prev) => [...prev, nextCursor]);
    void loadPools(nextCursor);
  };

  const handlePrevPage = () => {
    if (cursorStack.length <= 1) {
      return;
    }
    const nextStack = cursorStack.slice(0, -1);
    const prevCursor = nextStack[nextStack.length - 1];
    setCursorStack(nextStack);
    void loadPools(prevCursor);
  };

  const openDetailDrawer = async (pool: PoolRecord) => {
    setDetailPool(pool);
    setDetailOpen(true);
    setDetailTapes([]);
    setDetailError(null);
    setDetailTapesError(null);
    if (!selectedLibrary || !namespace) {
      return;
    }
    setDetailLoading(true);
    setDetailTapesLoading(true);
    try {
      const detailRes = await getPool(selectedLibrary, namespace, pool.id, selectedLogicalLibrary);
      setDetailPool(detailRes.pool);
    } catch (err) {
      setDetailError(`刷新最新存储池详情失败（当前显示列表快照）：${formatApiError(err)}`);
    } finally {
      setDetailLoading(false);
    }
    try {
      const tapesRes = await listPoolTapesSummary(selectedLibrary, namespace, pool.id);
      setDetailTapes(tapesRes.items ?? []);
    } catch (err) {
      setDetailTapes([]);
      setDetailTapesError(`加载池内磁带列表失败：${formatApiError(err)}`);
    } finally {
      setDetailTapesLoading(false);
    }
  };

  const resetCreateForm = () => {
    setCreateName('');
    setCreateFileLimit(1000000);
    setCreateMediaRestriction(DEFAULT_POOL_POLICY.media_restriction);
    setCreateMountLimit(DEFAULT_POOL_POLICY.mount_limit);
    setCreateLowSpaceEnabled(DEFAULT_POOL_POLICY.low_space_warning_enabled);
    setCreateLowSpaceThreshold(DEFAULT_POOL_POLICY.low_space_warning_threshold);
    setCreateNoSpaceEnabled(DEFAULT_POOL_POLICY.no_space_warning_enabled);
    setCreateTapesText('');
    setCreateConfirmFormat(false);
    setPreviewResult(null);
    setPreviewError(null);
    setCreateError(null);
    setPendingFormatPayload(null);
  };

  const parsedCreateTapes = useMemo(() => parseBarcodes(createTapesText), [createTapesText]);

  const handlePreviewCreate = async () => {
    if (!selectedLibrary || !namespace) {
      return;
    }
    const trimmedName = createName.trim();
    if (!trimmedName) {
      setPreviewError('请先填写存储池名称');
      return;
    }
    if (parsedCreateTapes.length === 0) {
      setPreviewError('预检仅适用于指定磁带条码建池');
      return;
    }
    setPreviewLoading(true);
    setPreviewError(null);
    try {
      const res = await previewCreatePool(
        selectedLibrary,
        namespace,
        {
          version: 1,
          name: trimmedName,
          file_limit: createFileLimit,
          tapes: parsedCreateTapes,
        },
        selectedLogicalLibrary,
      );
      setPreviewResult(res);
    } catch (err) {
      setPreviewResult(null);
      setPreviewError(formatApiError(err));
    } finally {
      setPreviewLoading(false);
    }
  };

  const executeCreatePool = async (payload: CreatePoolPayload) => {
    if (!selectedLibrary || !namespace) {
      return;
    }
    setCreateSubmitting(true);
    setCreateError(null);
    setActionError(null);
    const isTapeBacked = payload.tapes.length > 0;
    const statusPath = isTapeBacked
      ? `/libraries/${encodeURIComponent(selectedLibrary)}/admin/pool-create/${encodeURIComponent(payload.id)}`
      : `/libraries/${encodeURIComponent(selectedLibrary)}/admin/pools/${encodeURIComponent(payload.id)}`;

    try {
      const outcome = await submitManagedMutation<CreatePoolResponse>({
        operation: payload.id,
        librarySerial: selectedLibrary,
        namespace,
        kind: isTapeBacked ? 'pool-create' : 'pool-create-empty',
        summary: isTapeBacked
          ? `创建存储池 ${payload.name}（${payload.tapes.length} 盘磁带）`
          : `创建空存储池 ${payload.name}`,
        method: 'POST',
        path: `/libraries/${encodeURIComponent(selectedLibrary)}/admin/pools`,
        body: payload,
        logicalLibrary: selectedLogicalLibrary,
        statusPath,
      });

      if (outcome.outcome === 'unknown') {
        setPendingFormatPayload(null);
        setCreateOpen(false);
        setActionError(
          `创建存储池请求结果未知，已保留原建池 UUID（${payload.id}）为待核对意图，请前往「管理任务」页核对状态或按原 ID 重试。`,
        );
        return;
      }

      setPendingFormatPayload(null);
      setCreateOpen(false);
      if (isPoolCreateStatusResponse(outcome.data)) {
        creationPollFailuresRef.current = 0;
        setCreationPollStopped(false);
        setCreationPollWarning(null);
        setActiveCreation(outcome.data);
        if (outcome.data.status === 'succeeded') {
          msgApi.success(`存储池 ${payload.name} 创建成功`);
          void loadPools(currentCursor);
        } else {
          msgApi.info(`已提交选带建池任务（UUID：${payload.id}）`);
        }
      } else {
        msgApi.success(`空存储池 ${payload.name} 创建成功`);
        void loadPools(currentCursor);
      }
    } catch (err) {
      setPendingFormatPayload(null);
      setCreateError(formatApiError(err));
    } finally {
      setCreateSubmitting(false);
    }
  };

  const handleSubmitCreate = () => {
    const trimmedName = createName.trim();
    if (!trimmedName) {
      setCreateError('请填写存储池名称');
      return;
    }
    if (!createFileLimit || createFileLimit <= 0) {
      setCreateError('文件数上限必须为正整数');
      return;
    }

    const tapes = parsedCreateTapes;
    const effectiveConfirmFormat = tapes.length > 0 ? createConfirmFormat : false;
    const payload: CreatePoolPayload = {
      version: 1,
      id: generateOperationUuid(),
      name: trimmedName,
      file_limit: createFileLimit,
      created_at_millis: Date.now(),
      policy: {
        media_restriction: createMediaRestriction.trim() || 'none',
        mount_limit: createMountLimit,
        low_space_warning_enabled: createLowSpaceEnabled,
        low_space_warning_threshold: createLowSpaceThreshold,
        no_space_warning_enabled: createNoSpaceEnabled,
      },
      tapes,
      confirm_format: effectiveConfirmFormat,
    };

    if (tapes.length > 0 && effectiveConfirmFormat) {
      setPendingFormatPayload(payload);
      return;
    }
    void executeCreatePool(payload);
  };

  const openEditDrawer = (pool: PoolRecord) => {
    setEditingPool(pool);
    setEditName(pool.name);
    setEditFileLimit(pool.file_limit);
    setEditMediaRestriction(pool.policy.media_restriction);
    setEditMountLimit(pool.policy.mount_limit);
    setEditLowSpaceEnabled(pool.policy.low_space_warning_enabled);
    setEditLowSpaceThreshold(pool.policy.low_space_warning_threshold);
    setEditNoSpaceEnabled(pool.policy.no_space_warning_enabled);
    setEditError(null);
  };

  const handleSubmitEdit = async () => {
    if (!editingPool || !selectedLibrary || !namespace || !epoch) {
      setEditError('缺少有效的物理带库上下文或管理代次');
      return;
    }
    const patch: PoolPatch = {};
    const trimmedName = editName.trim();
    if (trimmedName && trimmedName !== editingPool.name) {
      patch.name = trimmedName;
    }
    if (editFileLimit !== editingPool.file_limit) {
      patch.file_limit = editFileLimit;
    }
    const trimmedMedia = editMediaRestriction.trim();
    if (trimmedMedia !== editingPool.policy.media_restriction) {
      patch.media_restriction = trimmedMedia;
    }
    if (editMountLimit !== editingPool.policy.mount_limit) {
      patch.mount_limit = editMountLimit;
    }
    if (editLowSpaceEnabled !== editingPool.policy.low_space_warning_enabled) {
      patch.low_space_warning_enabled = editLowSpaceEnabled;
    }
    if (editLowSpaceThreshold !== editingPool.policy.low_space_warning_threshold) {
      patch.low_space_warning_threshold = editLowSpaceThreshold;
    }
    if (editNoSpaceEnabled !== editingPool.policy.no_space_warning_enabled) {
      patch.no_space_warning_enabled = editNoSpaceEnabled;
    }

    if (Object.keys(patch).length === 0) {
      setEditError('未检测到任何策略变更');
      return;
    }

    const requestEnvelope = buildUpdatePoolRequest({
      library: selectedLibrary,
      namespace,
      epoch,
      poolId: editingPool.id,
      revision: editingPool.revision,
      patch,
      logicalLibrary: selectedLogicalLibrary,
    });

    setEditSubmitting(true);
    setEditError(null);
    try {
      const outcome = await submitManagedMutation<ManagementTask>({
        operation: requestEnvelope.operation,
        librarySerial: selectedLibrary,
        namespace,
        epoch,
        kind: 'pool',
        summary: `更新存储池策略 ${editingPool.name}`,
        method: 'PATCH',
        path: `/libraries/${encodeURIComponent(selectedLibrary)}/admin/pools/${encodeURIComponent(editingPool.id)}`,
        body: requestEnvelope,
        logicalLibrary: selectedLogicalLibrary,
      });

      if (outcome.outcome === 'confirmed') {
        msgApi.success(`已提交存储池策略修改任务（操作 ID：${requestEnvelope.operation}）`);
      }
      setEditingPool(null);
    } catch (err) {
      setEditError(formatApiError(err));
    } finally {
      setEditSubmitting(false);
    }
  };

  const handleConfirmDelete = async () => {
    if (!deletingPool || !selectedLibrary || !namespace || !epoch) {
      return;
    }
    const targetPool = deletingPool;
    const requestEnvelope = buildDeletePoolRequest({
      library: selectedLibrary,
      namespace,
      epoch,
      poolId: targetPool.id,
      revision: targetPool.revision,
      logicalLibrary: selectedLogicalLibrary,
    });

    setDeleteSubmitting(true);
    setActionError(null);
    try {
      const outcome = await submitManagedMutation<ManagementTask>({
        operation: requestEnvelope.operation,
        librarySerial: selectedLibrary,
        namespace,
        epoch,
        kind: 'pool-delete',
        summary: `删除存储池 ${targetPool.name}`,
        method: 'DELETE',
        path: `/libraries/${encodeURIComponent(selectedLibrary)}/admin/pools/${encodeURIComponent(targetPool.id)}`,
        body: requestEnvelope,
        logicalLibrary: selectedLogicalLibrary,
      });
      setDeletingPool(null);
      if (detailPool?.id === targetPool.id) {
        setDetailOpen(false);
      }
      if (outcome.outcome === 'confirmed') {
        msgApi.success(`已提交删除存储池任务（操作 ID：${requestEnvelope.operation}）`);
      }
    } catch (err) {
      setDeletingPool(null);
      setActionError(`删除存储池「${targetPool.name}」被拒绝：${formatApiError(err)}`);
    } finally {
      setDeleteSubmitting(false);
    }
  };

  const filteredPools = useMemo(() => {
    const q = searchText.trim().toLowerCase();
    if (!q) {
      return pools;
    }
    return pools.filter(
      (pool) => pool.name.toLowerCase().includes(q) || pool.id.toLowerCase().includes(q),
    );
  }, [pools, searchText]);

  const detailTapeStats = useMemo(() => {
    let online = 0;
    let offline = 0;
    let blacklisted = 0;
    detailTapes.forEach((tape) => {
      if (tape.blacklisted) {
        blacklisted += 1;
      }
      if (tape.online === true) {
        online += 1;
      } else if (tape.online === false || tape.offline === true) {
        offline += 1;
      }
    });
    return { total: detailTapes.length, online, offline, blacklisted };
  }, [detailTapes]);

  const columns: ColumnsType<PoolRecord> = [
    {
      title: '存储池名称',
      dataIndex: 'name',
      key: 'name',
      render: (name: string, record) => (
        <Button
          type="link"
          style={{ padding: 0, fontWeight: 500 }}
          onClick={() => void openDetailDrawer(record)}
        >
          {name}
        </Button>
      ),
    },
    {
      title: '池 UUID',
      dataIndex: 'id',
      key: 'id',
      render: (id: string) => <MonoText copyable>{id}</MonoText>,
    },
    {
      title: '文件数上限',
      dataIndex: 'file_limit',
      key: 'file_limit',
      render: (val: number) => <MonoText>{val.toLocaleString()}</MonoText>,
    },
    {
      title: '介质约束',
      key: 'media_restriction',
      render: (_, record) => <Tag>{record.policy?.media_restriction || 'none'}</Tag>,
    },
    {
      title: '挂载上限',
      key: 'mount_limit',
      render: (_, record) => <MonoText>{record.policy?.mount_limit ?? 0}</MonoText>,
    },
    {
      title: '修订号',
      dataIndex: 'revision',
      key: 'revision',
      width: 90,
      render: (rev: number) => <MonoText>{rev}</MonoText>,
    },
    {
      title: '创建时间',
      dataIndex: 'created_at_millis',
      key: 'created_at_millis',
      render: (ms: number) => formatMillis(ms),
    },
    {
      title: '操作',
      key: 'actions',
      width: 200,
      render: (_, record) => (
        <Space size={4}>
          <Button type="link" size="small" onClick={() => void openDetailDrawer(record)}>
            详情
          </Button>
          <Button
            type="link"
            size="small"
            disabled={isReadOnly}
            onClick={() => openEditDrawer(record)}
          >
            编辑策略
          </Button>
          <Button
            type="link"
            size="small"
            danger
            disabled={isReadOnly}
            onClick={() => setDeletingPool(record)}
          >
            删除
          </Button>
        </Space>
      ),
    },
  ];

  const previewTapeColumns: ColumnsType<PoolCreatePreviewTape> = [
    {
      title: '条码',
      dataIndex: 'barcode',
      key: 'barcode',
      render: (b: string) => <MonoText>{b}</MonoText>,
    },
    {
      title: '状态',
      dataIndex: 'status',
      key: 'status',
      render: (s: string) => <StatusPill tone={getTapeStatusTone(s)}>{s}</StatusPill>,
    },
    {
      title: '需格式化',
      dataIndex: 'format_required',
      key: 'format_required',
      render: (req?: boolean) => (req === true ? '是' : req === false ? '否' : '-'),
    },
    {
      title: '说明',
      key: 'detail',
      render: (_, row) => row.detail || row.reason || '-',
    },
  ];

  const detailTapeColumns: ColumnsType<PoolTapeSummaryItem> = [
    {
      title: '磁带条码',
      dataIndex: 'barcode',
      key: 'barcode',
      render: (b: string) => <MonoText>{b}</MonoText>,
    },
    {
      title: '状态',
      key: 'state',
      render: (_, row) => (
        <StatusPill tone={getTapeStatusTone(row.status)}>
          {row.state || row.status || 'unknown'}
        </StatusPill>
      ),
    },
    {
      title: '在线',
      key: 'online',
      render: (_, row) =>
        row.blacklisted ? (
          <StatusPill tone="error">黑名单</StatusPill>
        ) : row.online === true ? (
          <StatusPill tone="ok">在线</StatusPill>
        ) : row.online === false ? (
          <StatusPill tone="warning">离线</StatusPill>
        ) : (
          '-'
        ),
    },
  ];

  const activeCreationMeta = activeCreation
    ? getPoolCreateStatusMeta(activeCreation.status)
    : null;

  return (
    <Space direction="vertical" size={16} style={{ width: '100%' }}>
      {msgContextHolder}

      {actionError && (
        <Alert
          type="error"
          showIcon
          closable
          onClose={() => setActionError(null)}
          message="存储池操作未完成或被拒绝"
          description={actionError}
        />
      )}

      {activeCreation && activeCreationMeta && (
        <Card
          size="small"
          style={{ borderColor: '#e0e7ef', borderRadius: 6 }}
          title={
            <Space>
              <span>选带建池进度追踪</span>
              <StatusPill tone={activeCreationMeta.tone}>{activeCreationMeta.label}</StatusPill>
            </Space>
          }
          extra={
            <Space>
              <Button
                size="small"
                loading={creationRefreshing}
                onClick={() => void refreshCreationStatus(false)}
              >
                刷新建池状态
              </Button>
              {(isTerminalPoolCreateStatus(activeCreation.status) || creationPollStopped) && (
                <Button
                  size="small"
                  type="text"
                  onClick={() => {
                    setActiveCreation(null);
                    setCreationPollStopped(false);
                    setCreationPollWarning(null);
                  }}
                >
                  关闭提示
                </Button>
              )}
            </Space>
          }
        >
          {creationPollWarning && (
            <Alert
              type="warning"
              showIcon
              style={{ marginBottom: 12 }}
              message="自动轮询已停止"
              description={creationPollWarning}
            />
          )}
          <Descriptions size="small" column={3}>
            <Descriptions.Item label="存储池名称">{activeCreation.name}</Descriptions.Item>
            <Descriptions.Item label="建池 UUID">
              <MonoText copyable>{activeCreation.id}</MonoText>
            </Descriptions.Item>
            <Descriptions.Item label="确认格式化">
              {activeCreation.confirm_format ? '是' : '否'}
            </Descriptions.Item>
            {activeCreation.active_tape && (
              <Descriptions.Item label="当前处理磁带">
                <MonoText>{activeCreation.active_tape.barcode}</MonoText>（
                {activeCreation.active_tape.status || '-'}）
              </Descriptions.Item>
            )}
            {activeCreation.detail && (
              <Descriptions.Item label="后端说明" span={3}>
                {activeCreation.detail}
              </Descriptions.Item>
            )}
          </Descriptions>
        </Card>
      )}

      <Card
        style={{ borderColor: '#e0e7ef', borderRadius: 6 }}
        title={
          <Space>
            <span>存储池</span>
            {selectedLibrary && (
              <Typography.Text type="secondary" style={{ fontSize: 13, fontWeight: 400 }}>
                物理带库：<MonoText>{selectedLibrary}</MonoText>
              </Typography.Text>
            )}
          </Space>
        }
        extra={
          <Space wrap>
            <Select
              aria-label="逻辑带库筛选"
              allowClear
              placeholder="全部逻辑带库"
              style={{ width: 200 }}
              value={selectedLogicalLibrary}
              onChange={handleLogicalLibraryChange}
              options={logicalLibraries.map((ll) => ({
                value: ll.id,
                label: ll.name,
              }))}
            />
            <Input
              allowClear
              prefix={<SearchOutlined />}
              placeholder="按存储池名称或 UUID 搜索"
              style={{ width: 220 }}
              value={searchText}
              onChange={(e) => setSearchText(e.target.value)}
            />
            <Button
              icon={<SearchOutlined />}
              disabled={!selectedLibrary || !namespace}
              onClick={() => {
                setLookupUuid(activeCreation?.id ?? '');
                setLookupError(null);
                setLookupResult(null);
                setLookupOpen(true);
              }}
            >
              按建池 UUID 查询进度
            </Button>
            <Button
              icon={<ReloadOutlined />}
              onClick={() => void loadPools(currentCursor)}
              loading={loading}
            >
              刷新
            </Button>
            <Button
              type="primary"
              icon={<PlusOutlined />}
              disabled={isReadOnly || !selectedLibrary || !namespace}
              onClick={() => {
                resetCreateForm();
                setCreateOpen(true);
              }}
            >
              新建存储池
            </Button>
          </Space>
        }
      >
        {error && (
          <Alert
            type="error"
            showIcon
            message="加载存储池列表失败"
            description={error}
            style={{ marginBottom: 16 }}
          />
        )}

        <Table<PoolRecord>
          rowKey="id"
          columns={columns}
          dataSource={filteredPools}
          loading={loading}
          pagination={false}
          size="middle"
          locale={{ emptyText: '当前作用域下暂无存储池' }}
        />

        <div
          style={{
            display: 'flex',
            justifyContent: 'space-between',
            alignItems: 'center',
            marginTop: 16,
          }}
        >
          <Typography.Text type="secondary">
            当前第 {cursorStack.length} 页（本页 {filteredPools.length} 项）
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

      {/* Right-side Detail Drawer */}
      <Drawer
        title={detailPool ? `存储池详情：${detailPool.name}` : '存储池详情'}
        open={detailOpen}
        onClose={() => setDetailOpen(false)}
        width={600}
        extra={
          detailPool && (
            <Space>
              <Button
                size="small"
                disabled={isReadOnly}
                onClick={() => {
                  setDetailOpen(false);
                  openEditDrawer(detailPool);
                }}
              >
                编辑策略
              </Button>
              <Button
                size="small"
                danger
                disabled={isReadOnly}
                onClick={() => setDeletingPool(detailPool)}
              >
                删除存储池
              </Button>
            </Space>
          )
        }
      >
        {detailPool && (
          <Space direction="vertical" size={16} style={{ width: '100%' }}>
            {detailError && (
              <Alert type="warning" showIcon message="存储池详情刷新失败" description={detailError} />
            )}
            <Descriptions bordered size="small" column={1} title="基础信息">
              <Descriptions.Item label="池 UUID">
                <MonoText copyable>{detailPool.id}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="名称">{detailPool.name}</Descriptions.Item>
              <Descriptions.Item label="物理带库">
                <MonoText>{detailPool.library_serial}</MonoText>
              </Descriptions.Item>
              {selectedLogicalLibrary && (
                <Descriptions.Item label="逻辑带库作用域">
                  <MonoText>{selectedLogicalLibrary}</MonoText>
                </Descriptions.Item>
              )}
              <Descriptions.Item label="文件数上限">
                <MonoText>{detailPool.file_limit.toLocaleString()}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="修订号">
                <MonoText>{detailPool.revision}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="创建时间">
                {detailPool.created_at || formatMillis(detailPool.created_at_millis)}
              </Descriptions.Item>
            </Descriptions>

            <Descriptions bordered size="small" column={1} title="策略属性">
              <Descriptions.Item label="介质约束 (media_restriction)">
                {detailPool.policy.media_restriction}
              </Descriptions.Item>
              <Descriptions.Item label="挂载上限 (mount_limit)">
                <MonoText>{detailPool.policy.mount_limit}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="低空间告警">
                {detailPool.policy.low_space_warning_enabled ? '已启用' : '未启用'}（阈值：
                {detailPool.policy.low_space_warning_threshold}）
              </Descriptions.Item>
              <Descriptions.Item label="无空间告警">
                {detailPool.policy.no_space_warning_enabled ? '已启用' : '未启用'}
              </Descriptions.Item>
            </Descriptions>

            <div>
              <Typography.Title level={5} style={{ marginBottom: 8 }}>
                池内磁带概况（共 {detailTapeStats.total} 盘：在线 {detailTapeStats.online} / 离线{' '}
                {detailTapeStats.offline} / 黑名单 {detailTapeStats.blacklisted}）
              </Typography.Title>
              {detailTapesError && (
                <Alert
                  type="error"
                  showIcon
                  style={{ marginBottom: 8 }}
                  message="加载池内磁带失败"
                  description={detailTapesError}
                />
              )}
              <Table<PoolTapeSummaryItem>
                rowKey="barcode"
                size="small"
                loading={detailLoading || detailTapesLoading}
                columns={detailTapeColumns}
                dataSource={detailTapes}
                pagination={false}
                locale={{ emptyText: '当前池内无归属磁带' }}
              />
            </div>
          </Space>
        )}
      </Drawer>

      {/* Create Pool Drawer */}
      <Drawer
        title="新建存储池"
        open={createOpen}
        onClose={() => setCreateOpen(false)}
        width={600}
        destroyOnHidden
        footer={
          <div style={{ display: 'flex', justifyContent: 'space-between' }}>
            <Button
              onClick={() => void handlePreviewCreate()}
              loading={previewLoading}
              disabled={parsedCreateTapes.length === 0 || !createName.trim() || createSubmitting}
            >
              预检（Preview）
            </Button>
            <Space>
              <Button onClick={() => setCreateOpen(false)} disabled={createSubmitting}>
                取消
              </Button>
              <Button type="primary" loading={createSubmitting} onClick={handleSubmitCreate}>
                提交创建
              </Button>
            </Space>
          </div>
        }
      >
        <Space direction="vertical" size={14} style={{ width: '100%' }}>
          {selectedLogicalLibrary && (
            <Alert
              type="info"
              showIcon
              message={
                <span>
                  将在当前逻辑带库作用域下创建：<MonoText>{selectedLogicalLibrary}</MonoText>
                </span>
              }
            />
          )}

          {createError && (
            <Alert type="error" showIcon message="创建存储池失败" description={createError} />
          )}

          <Form layout="vertical">
            <Form.Item label="存储池名称" required>
              <Input
                value={createName}
                onChange={(e) => {
                  setCreateName(e.target.value);
                  setPreviewResult(null);
                }}
                placeholder="例如：archive-pool"
              />
            </Form.Item>

            <Form.Item label="文件数上限 (file_limit)" required>
              <InputNumber
                style={{ width: '100%' }}
                min={1}
                value={createFileLimit}
                onChange={(v) => setCreateFileLimit(typeof v === 'number' ? v : 1000000)}
              />
            </Form.Item>

            <Form.Item
              label="目标磁带条码（可选）"
              extra="留空则创建空存储池；填写条码则执行选带建池，支持先点击左下角「预检（Preview）」"
            >
              <Input.TextArea
                rows={3}
                value={createTapesText}
                onChange={(e) => {
                  setCreateTapesText(e.target.value);
                  setPreviewResult(null);
                  if (parseBarcodes(e.target.value).length === 0) {
                    setCreateConfirmFormat(false);
                  }
                }}
                placeholder="输入磁带条码（多个条码用逗号、空格或换行分隔，留空则创建空池）"
              />
            </Form.Item>

            <Form.Item>
              <Checkbox
                checked={createConfirmFormat}
                disabled={parsedCreateTapes.length === 0}
                onChange={(e) => setCreateConfirmFormat(e.target.checked)}
              >
                确认格式化目标磁带（confirm_format，提交前需通过高危二次确认）
              </Checkbox>
            </Form.Item>

            <Divider orientation="left" plain style={{ margin: '12px 0' }}>
              初始策略配置
            </Divider>

            <Form.Item label="介质约束 (media_restriction)">
              <Input
                value={createMediaRestriction}
                onChange={(e) => setCreateMediaRestriction(e.target.value)}
                placeholder="none"
              />
            </Form.Item>

            <Form.Item label="挂载上限 (mount_limit)">
              <InputNumber
                style={{ width: '100%' }}
                min={0}
                max={32767}
                value={createMountLimit}
                onChange={(v) => setCreateMountLimit(typeof v === 'number' ? v : 0)}
              />
            </Form.Item>

            <Space size={24}>
              <Form.Item label="低空间告警">
                <Switch checked={createLowSpaceEnabled} onChange={setCreateLowSpaceEnabled} />
              </Form.Item>
              <Form.Item label="低空间告警阈值">
                <InputNumber
                  min={0}
                  max={32767}
                  value={createLowSpaceThreshold}
                  onChange={(v) => setCreateLowSpaceThreshold(typeof v === 'number' ? v : 0)}
                />
              </Form.Item>
              <Form.Item label="无空间告警">
                <Switch checked={createNoSpaceEnabled} onChange={setCreateNoSpaceEnabled} />
              </Form.Item>
            </Space>
          </Form>

          {previewError && (
            <Alert type="error" showIcon message="建池预检失败" description={previewError} />
          )}

          {previewResult && (
            <Card
              size="small"
              title={
                <Space>
                  <span>预检结果</span>
                  <StatusPill tone={previewResult.status === 'eligible' ? 'ok' : 'error'}>
                    {previewResult.status === 'eligible'
                      ? '可创建 (eligible)'
                      : `受阻 (${previewResult.status})`}
                  </StatusPill>
                </Space>
              }
            >
              <Space direction="vertical" size={8} style={{ width: '100%' }}>
                <Typography.Text>
                  池名称可用：{previewResult.name_available ? '是' : '否'}
                  {previewResult.detail ? `；说明：${previewResult.detail}` : ''}
                </Typography.Text>
                <Table<PoolCreatePreviewTape>
                  rowKey="barcode"
                  size="small"
                  columns={previewTapeColumns}
                  dataSource={previewResult.tapes ?? []}
                  pagination={false}
                />
              </Space>
            </Card>
          )}
        </Space>
      </Drawer>

      {/* Edit Pool Policy Drawer */}
      <Drawer
        title={editingPool ? `编辑存储池策略：${editingPool.name}` : '编辑存储池策略'}
        open={Boolean(editingPool)}
        onClose={() => setEditingPool(null)}
        width={520}
        destroyOnHidden
        footer={
          <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8 }}>
            <Button onClick={() => setEditingPool(null)} disabled={editSubmitting}>
              取消
            </Button>
            <Button
              type="primary"
              loading={editSubmitting}
              onClick={() => void handleSubmitEdit()}
            >
              保存策略
            </Button>
          </div>
        }
      >
        {editingPool && (
          <Space direction="vertical" size={14} style={{ width: '100%' }}>
            <Descriptions size="small" column={1} bordered>
              <Descriptions.Item label="池 UUID">
                <MonoText>{editingPool.id}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="当前修订号">
                <MonoText>{editingPool.revision}</MonoText>
              </Descriptions.Item>
            </Descriptions>

            {editError && (
              <Alert type="error" showIcon message="提交策略修改失败" description={editError} />
            )}

            <Form layout="vertical">
              <Form.Item label="存储池名称">
                <Input
                  aria-label="存储池名称"
                  value={editName}
                  onChange={(e) => setEditName(e.target.value)}
                />
              </Form.Item>
              <Form.Item label="文件数上限 (file_limit)">
                <InputNumber
                  aria-label="文件数上限 (file_limit)"
                  style={{ width: '100%' }}
                  min={1}
                  value={editFileLimit}
                  onChange={(v) => setEditFileLimit(typeof v === 'number' ? v : 1)}
                />
              </Form.Item>
              <Form.Item label="介质约束 (media_restriction)">
                <Input
                  aria-label="介质约束 (media_restriction)"
                  value={editMediaRestriction}
                  onChange={(e) => setEditMediaRestriction(e.target.value)}
                />
              </Form.Item>
              <Form.Item label="挂载上限 (mount_limit)">
                <InputNumber
                  aria-label="挂载上限 (mount_limit)"
                  style={{ width: '100%' }}
                  min={0}
                  max={32767}
                  value={editMountLimit}
                  onChange={(v) => setEditMountLimit(typeof v === 'number' ? v : 0)}
                />
              </Form.Item>
              <Space size={24}>
                <Form.Item label="低空间告警">
                  <Switch checked={editLowSpaceEnabled} onChange={setEditLowSpaceEnabled} />
                </Form.Item>
                <Form.Item label="低空间告警阈值">
                  <InputNumber
                    min={0}
                    max={32767}
                    value={editLowSpaceThreshold}
                    onChange={(v) => setEditLowSpaceThreshold(typeof v === 'number' ? v : 0)}
                  />
                </Form.Item>
                <Form.Item label="无空间告警">
                  <Switch checked={editNoSpaceEnabled} onChange={setEditNoSpaceEnabled} />
                </Form.Item>
              </Space>
            </Form>
          </Space>
        )}
      </Drawer>

      {/* Lookup Pool Creation Progress Drawer (US 28) */}
      <Drawer
        title="按建池 UUID 查询进度"
        open={lookupOpen}
        onClose={() => setLookupOpen(false)}
        width={520}
        destroyOnHidden
      >
        <Space direction="vertical" size={14} style={{ width: '100%' }}>
          <Typography.Text type="secondary">
            输入选带建池操作生成的 UUID，查询后端持久化建池进度（刷新页面后仍可追踪）。
          </Typography.Text>
          <Space.Compact style={{ width: '100%' }}>
            <Input
              aria-label="建池 UUID"
              placeholder="例如：aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"
              value={lookupUuid}
              onChange={(e) => setLookupUuid(e.target.value)}
              onPressEnter={() => void handleLookupPoolCreate()}
            />
            <Button
              type="primary"
              loading={lookupLoading}
              onClick={() => void handleLookupPoolCreate()}
            >
              查询进度
            </Button>
          </Space.Compact>

          {lookupError && (
            <Alert type="error" showIcon message="查询建池进度失败" description={lookupError} />
          )}

          {lookupResult && (
            <Descriptions bordered size="small" column={1} title="建池进度回执">
              <Descriptions.Item label="建池 UUID">
                <MonoText copyable>{lookupResult.id}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="存储池名称">{lookupResult.name}</Descriptions.Item>
              <Descriptions.Item label="状态">
                <StatusPill tone={getPoolCreateStatusMeta(lookupResult.status).tone}>
                  {getPoolCreateStatusMeta(lookupResult.status).label}
                </StatusPill>
              </Descriptions.Item>
              <Descriptions.Item label="确认格式化">
                {lookupResult.confirm_format ? '是' : '否'}
              </Descriptions.Item>
              {lookupResult.active_tape && (
                <Descriptions.Item label="当前处理磁带">
                  <MonoText>{lookupResult.active_tape.barcode}</MonoText>（
                  {lookupResult.active_tape.status || '-'}）
                </Descriptions.Item>
              )}
              {lookupResult.detail && (
                <Descriptions.Item label="后端说明">{lookupResult.detail}</Descriptions.Item>
              )}
            </Descriptions>
          )}
        </Space>
      </Drawer>

      {/* Destructive Gate: confirm_format Create Pool */}
      <DestructiveConfirmModal
        open={Boolean(pendingFormatPayload)}
        title="确认格式化磁带并创建存储池"
        actionLabel="格式化建池 (confirm_format)"
        librarySerial={selectedLibrary ?? '-'}
        targetLabel={pendingFormatPayload ? pendingFormatPayload.tapes.join(', ') : '-'}
        impactSummary="启用 confirm_format 将对列出的目标磁带执行不可逆初始化与格式化操作，磁带上原有数据将被永久清除。"
        loading={createSubmitting}
        onConfirm={() => {
          if (pendingFormatPayload) {
            void executeCreatePool(pendingFormatPayload);
          }
        }}
        onCancel={() => setPendingFormatPayload(null)}
      />

      {/* Destructive Gate: Delete Pool */}
      <DestructiveConfirmModal
        open={Boolean(deletingPool)}
        title="确认删除存储池"
        actionLabel="删除存储池 (pool-delete)"
        librarySerial={selectedLibrary ?? '-'}
        targetLabel={deletingPool ? `${deletingPool.name} (${deletingPool.id})` : '-'}
        requireTypedTarget={deletingPool?.name}
        impactSummary="删除存储池为不可逆操作。仅允许删除不包含磁带且无目录项的空池；若池内仍有磁带或目录项，后端将拒绝本次删除并返回具体原因。"
        loading={deleteSubmitting}
        onConfirm={handleConfirmDelete}
        onCancel={() => setDeletingPool(null)}
      />
    </Space>
  );
};

export default PoolsPage;
