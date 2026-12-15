import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  Alert,
  Button,
  Card,
  Descriptions,
  Drawer,
  Input,
  InputNumber,
  Modal,
  Segmented,
  Select,
  Space,
  Switch,
  Table,
  Tabs,
  Tag,
  Tooltip,
  Typography,
  message,
} from 'antd';
import type { ColumnsType } from 'antd/es/table';
import { PlusOutlined, ReloadOutlined, SearchOutlined } from '@ant-design/icons';
import { MonoText } from '@/components/MonoText';
import { PageHeaderBar } from '@/components/PageHeaderBar';
import { StatusPill } from '@/components/StatusPill';
import type { StatusPillTone } from '@/components/StatusPill';
import { ALL_LIBRARIES, useLibraryContext } from '@/context/LibraryContext';
import { useTaskTracker } from '@/context/TaskTrackerContext';
import { ApiError, formatUserFacingError } from '@/services/http';
import {
  buildDeletePoolRequest,
  buildUpdatePoolRequest,
  computePoolCapacityStats,
  computePoolDiff,
  getPool,
  getPoolCreateStatus,
  isPoolCreateStatusResponse,
  isTerminalPoolCreateStatus,
  listLogicalLibraryOptions,
  listPoolTapesSummary,
  listPools,
  listPoolsAcrossLibraries,
  loadPoolCreateReceipts,
  savePoolCreateReceipt,
} from '@/services/poolsApi';
import type {
  CreatePoolPayload,
  CreatePoolResponse,
  LogicalLibraryOption,
  PoolCapacityStats,
  PoolCreatePreviewTape,
  PoolCreateStatus,
  PoolCreateStatusResponse,
  PoolDiffItem,
  PoolPatch,
  PoolRecord,
  PoolTapeSummaryItem,
  SavedPoolCreateReceipt,
} from '@/services/poolsApi';
import { formatCapacityDisplay } from '@/services/tapesApi';
import type { CapacityUnit } from '@/services/tapesApi';
import type { ManagementTask } from '@/services/tasksApi';
import { PoolCreateWizardDrawer } from './PoolCreateWizardDrawer';
import { PoolDetailDrawer } from './PoolDetailDrawer';
import { ReplicatedPoolsTab } from './ReplicatedPoolsTab';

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

function getPoolCreateStatusMeta(status: PoolCreateStatus | string): {
  label: string;
  tone: StatusPillTone;
} {
  switch (status) {
    case 'queued':
      return { label: '排队中', tone: 'neutral' };
    case 'running':
      return { label: '执行中', tone: 'warning' };
    case 'succeeded':
      return { label: '已完成', tone: 'ok' };
    case 'blocked':
      return { label: '受阻', tone: 'error' };
    case 'failed':
      return { label: '失败', tone: 'error' };
    case 'cancelled':
      return { label: '已取消', tone: 'neutral' };
    default:
      return { label: status, tone: 'neutral' };
  }
}

function getPoolKey(pool: Pick<PoolRecord, 'library_serial' | 'id'>): string {
  return `${pool.library_serial}:${pool.id}`;
}

const PoolsPage: React.FC = () => {
  const {
    libraries,
    selectedLibrary,
    isAllLibraries,
    selectedLibrarySerial,
    activeLibrary,
    namespace,
    epoch,
    contextsByLibrary,
    isReadOnly,
    selectLibrary,
    getContextForLibrary,
  } = useLibraryContext();
  const { trackedTasks, activeTasks, submitManagedMutation, subscribeTaskTerminal } =
    useTaskTracker();
  const [msgApi, msgContextHolder] = message.useMessage();

  const [activeTab, setActiveTab] = useState<'standard' | 'replicated'>('standard');
  const [unit, setUnit] = useState<CapacityUnit>('decimal');

  // Logical library options & active filter
  const [logicalLibraries, setLogicalLibraries] = useState<LogicalLibraryOption[]>([]);
  const [selectedLogicalLibrary, setSelectedLogicalLibrary] = useState<string | undefined>(
    undefined,
  );

  // Pool list & pagination
  const [pools, setPools] = useState<PoolRecord[]>([]);
  const [statsByPoolKey, setStatsByPoolKey] = useState<Record<string, PoolCapacityStats>>({});
  const [nextCursor, setNextCursor] = useState<string | null>(null);
  const [cursorStack, setCursorStack] = useState<(string | undefined)[]>([undefined]);
  const [searchText, setSearchText] = useState('');
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [partialFailureInfo, setPartialFailureInfo] = useState<{
    loadedCount: number;
    totalCount: number;
    failedSerials: string[];
  } | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);
  const [pageRefreshedAt, setPageRefreshedAt] = useState<string | null>(null);

  // Detail drawer state
  const [detailOpen, setDetailOpen] = useState(false);
  const [detailPool, setDetailPool] = useState<PoolRecord | null>(null);
  const [detailLoading, setDetailLoading] = useState(false);
  const [detailError, setDetailError] = useState<string | null>(null);
  const [detailTapes, setDetailTapes] = useState<PoolTapeSummaryItem[]>([]);
  const [detailTapesLoading, setDetailTapesLoading] = useState(false);
  const [detailTapesError, setDetailTapesError] = useState<string | null>(null);

  // Create wizard state
  const [createOpen, setCreateOpen] = useState(false);
  const [createSubmitting, setCreateSubmitting] = useState(false);
  const [createError, setCreateError] = useState<string | null>(null);

  // Active tape-backed pool creation tracker + session receipts (AC10)
  const [activeCreation, setActiveCreation] = useState<PoolCreateStatusResponse | null>(null);
  const [creationRefreshing, setCreationRefreshing] = useState(false);
  const [creationPollStopped, setCreationPollStopped] = useState(false);
  const [creationPollWarning, setCreationPollWarning] = useState<string | null>(null);
  const [savedReceipts, setSavedReceipts] = useState<SavedPoolCreateReceipt[]>(() =>
    loadPoolCreateReceipts(),
  );
  const creationPollFailuresRef = useRef(0);

  // Pool creation UUID lookup drawer
  const [lookupOpen, setLookupOpen] = useState(false);
  const [lookupLibrarySerial, setLookupLibrarySerial] = useState<string>('');
  const [lookupUuid, setLookupUuid] = useState('');
  const [lookupLoading, setLookupLoading] = useState(false);
  const [lookupError, setLookupError] = useState<string | null>(null);
  const [lookupResult, setLookupResult] = useState<PoolCreateStatusResponse | null>(null);

  // Edit pool policy drawer (with diff preview)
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

  // Delete pool confirmation modal
  const [deletingPool, setDeletingPool] = useState<PoolRecord | null>(null);
  const [deleteSubmitting, setDeleteSubmitting] = useState(false);

  const currentCursor = cursorStack[cursorStack.length - 1];
  const fetchSeqRef = useRef(0);
  const llSeqRef = useRef(0);

  const libraryNameMap = useMemo(() => {
    const map = new Map<string, string>();
    libraries.forEach((lib) => {
      map.set(
        lib.library_serial,
        lib.name && lib.name !== lib.library_serial
          ? `${lib.name} (${lib.library_serial})`
          : lib.library_serial,
      );
    });
    return map;
  }, [libraries]);

  const getLibraryDisplay = useCallback(
    (serial?: string | null): string => {
      if (!serial) {
        return '—';
      }
      return libraryNameMap.get(serial) ?? serial;
    },
    [libraryNameMap],
  );

  const getNamespaceForLibrary = useCallback(
    async (serial: string): Promise<string | null> => {
      if (serial === selectedLibrarySerial && namespace) {
        return namespace;
      }
      const cached = contextsByLibrary[serial]?.namespace;
      if (cached) {
        return cached;
      }
      const fromLib = libraries.find((l) => l.library_serial === serial)?.namespace;
      if (fromLib) {
        return fromLib;
      }
      const ctx = await getContextForLibrary(serial);
      return ctx?.namespace ?? null;
    },
    [selectedLibrarySerial, namespace, contextsByLibrary, libraries, getContextForLibrary],
  );

  const getEpochForLibrary = useCallback(
    async (serial: string): Promise<number | null> => {
      if (serial === selectedLibrarySerial && epoch !== null) {
        return epoch;
      }
      const cached = contextsByLibrary[serial]?.window?.accepting;
      if (typeof cached === 'number') {
        return cached;
      }
      const ctx = await getContextForLibrary(serial);
      return ctx?.window?.accepting ?? null;
    },
    [selectedLibrarySerial, epoch, contextsByLibrary, getContextForLibrary],
  );

  const hydratePoolStats = useCallback(
    async (poolList: PoolRecord[], seq: number, signal?: AbortSignal) => {
      if (poolList.length === 0) {
        setStatsByPoolKey({});
        return;
      }
      const settled = await Promise.allSettled(
        poolList.map(async (pool) => {
          const ns = await getNamespaceForLibrary(pool.library_serial);
          if (!ns) {
            return null;
          }
          const res = await listPoolTapesSummary(pool.library_serial, ns, pool.id, {
            limit: 100,
            signal,
          });
          return {
            key: getPoolKey(pool),
            stats: computePoolCapacityStats(res.items ?? []),
          };
        }),
      );
      if (signal?.aborted || fetchSeqRef.current !== seq) {
        return;
      }
      const nextStats: Record<string, PoolCapacityStats> = {};
      settled.forEach((res) => {
        if (res.status === 'fulfilled' && res.value) {
          nextStats[res.value.key] = res.value.stats;
        }
      });
      setStatsByPoolKey(nextStats);
    },
    [getNamespaceForLibrary],
  );

  const loadPools = useCallback(
    async (cursor?: string, llOverride?: string | null, signal?: AbortSignal) => {
      const seq = ++fetchSeqRef.current;
      setLoading(true);
      setError(null);
      setPartialFailureInfo(null);

      try {
        if (isAllLibraries) {
          if (libraries.length === 0) {
            if (!signal?.aborted && fetchSeqRef.current === seq) {
              setPools([]);
              setStatsByPoolKey({});
              setNextCursor(null);
              setPageRefreshedAt(new Date().toISOString());
            }
            return;
          }

          const failedContextSerials: string[] = [];
          const targets: Array<{ library_serial: string; namespace: string }> = [];

          const ctxResults = await Promise.allSettled(
            libraries.map(async (lib) => {
              const ns = await getNamespaceForLibrary(lib.library_serial);
              if (!ns) {
                throw new Error('无法获取物理带库上下文');
              }
              return { library_serial: lib.library_serial, namespace: ns };
            }),
          );

          if (signal?.aborted || fetchSeqRef.current !== seq) {
            return;
          }

          ctxResults.forEach((res, idx) => {
            const serial = libraries[idx].library_serial;
            if (res.status === 'fulfilled') {
              targets.push(res.value);
            } else {
              failedContextSerials.push(serial);
            }
          });

          if (targets.length === 0) {
            if (!signal?.aborted && fetchSeqRef.current === seq) {
              setPools([]);
              setError('所有物理带库均加载失败，请稍后刷新重试');
            }
            return;
          }

          const crossResult = await listPoolsAcrossLibraries(targets, {
            limit: PAGE_LIMIT,
            signal,
          });

          if (signal?.aborted || fetchSeqRef.current !== seq) {
            return;
          }

          const allFailed = [
            ...failedContextSerials,
            ...crossResult.failedLibraries.map((f) => f.library_serial),
          ];
          if (allFailed.length > 0) {
            setPartialFailureInfo({
              loadedCount: crossResult.loadedLibraries.length,
              totalCount: libraries.length,
              failedSerials: allFailed,
            });
          }

          setPools(crossResult.items);
          setNextCursor(null);
          setPageRefreshedAt(new Date().toISOString());
          void hydratePoolStats(crossResult.items, seq, signal);
          return;
        }

        if (!selectedLibrarySerial || !namespace) {
          if (!signal?.aborted && fetchSeqRef.current === seq) {
            setPools([]);
            setStatsByPoolKey({});
            setNextCursor(null);
          }
          return;
        }

        const ll = llOverride === null ? undefined : (llOverride ?? selectedLogicalLibrary);
        const res = await listPools(selectedLibrarySerial, namespace, {
          logicalLibrary: ll,
          after: cursor,
          limit: PAGE_LIMIT,
          signal,
        });

        if (signal?.aborted || fetchSeqRef.current !== seq) {
          return;
        }

        const tagged = (res.items ?? []).map((p) => ({
          ...p,
          library_serial: p.library_serial || selectedLibrarySerial,
          logical_library_id: p.logical_library_id ?? res.logical_library ?? ll ?? null,
        }));
        setPools(tagged);
        setNextCursor(res.next ?? null);
        setPageRefreshedAt(new Date().toISOString());
        void hydratePoolStats(tagged, seq, signal);
      } catch (err) {
        if (!signal?.aborted && fetchSeqRef.current === seq) {
          setError(formatUserFacingError(err));
        }
      } finally {
        if (!signal?.aborted && fetchSeqRef.current === seq) {
          setLoading(false);
        }
      }
    },
    [
      isAllLibraries,
      libraries,
      getNamespaceForLibrary,
      hydratePoolStats,
      selectedLibrarySerial,
      namespace,
      selectedLogicalLibrary,
    ],
  );

  // Reset scope and pagination when physical library changes (AC02)
  useEffect(() => {
    fetchSeqRef.current += 1;
    llSeqRef.current += 1;
    setSelectedLogicalLibrary(undefined);
    setLogicalLibraries([]);
    setPools([]);
    setStatsByPoolKey({});
    setCursorStack([undefined]);
    setNextCursor(null);
    setSearchText('');
    setActionError(null);
    setPartialFailureInfo(null);
    setDetailOpen(false);
    setDetailPool(null);
  }, [selectedLibrary]);

  // Load logical library options for concrete physical library
  useEffect(() => {
    if (!selectedLibrarySerial || !namespace) {
      setLogicalLibraries([]);
      return undefined;
    }
    const seq = ++llSeqRef.current;
    const controller = new AbortController();
    void listLogicalLibraryOptions(selectedLibrarySerial, namespace, controller.signal)
      .then((items) => {
        if (!controller.signal.aborted && llSeqRef.current === seq) {
          setLogicalLibraries(items);
        }
      })
      .catch(() => {
        if (!controller.signal.aborted && llSeqRef.current === seq) {
          setLogicalLibraries([]);
        }
      });
    return () => controller.abort();
  }, [selectedLibrarySerial, namespace]);

  // Fetch pools when scope/cursor changes
  useEffect(() => {
    const controller = new AbortController();
    void loadPools(currentCursor, selectedLogicalLibrary ?? null, controller.signal);
    return () => controller.abort();
  }, [loadPools, currentCursor, selectedLogicalLibrary]);

  // Subscribe to management task completions (pool policy edit / pool delete)
  useEffect(() => {
    return subscribeTaskTerminal((task) => {
      if (!isAllLibraries && task.library_serial !== selectedLibrarySerial) {
        return;
      }
      const kind = task.request?.change?.kind;
      if (kind !== 'pool' && kind !== 'pool-delete') {
        return;
      }
      if (task.status === 'succeeded') {
        void loadPools(currentCursor);
      } else if (task.status === 'failed' && kind === 'pool-delete') {
        // Keep pool record in list on delete failure!
        const detail =
          task.result && typeof task.result === 'object' && typeof task.result.detail === 'string'
            ? task.result.detail
            : '请确认池内无归属磁带且无活动写入后重试';
        setActionError(`删除磁带池失败（原记录已保留）：${detail}`);
      }
    });
  }, [currentCursor, isAllLibraries, loadPools, selectedLibrarySerial, subscribeTaskTerminal]);

  // Poll active tape-backed pool creation status by pool UUID
  const refreshCreationStatus = useCallback(
    async (silent = false): Promise<'ok' | 'stop' | 'retry'> => {
      if (!activeCreation) {
        return 'stop';
      }
      const ns = await getNamespaceForLibrary(activeCreation.library_serial);
      if (!ns) {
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
          activeCreation.library_serial,
          ns,
          activeCreation.id,
          activeCreation.logical_library ?? undefined,
          { silent },
        );
        creationPollFailuresRef.current = 0;
        setCreationPollWarning(null);
        setActiveCreation(updated);
        setSavedReceipts(
          savePoolCreateReceipt({
            id: updated.id,
            name: updated.name,
            library_serial: updated.library_serial,
            logical_library: updated.logical_library,
            status: updated.status,
            created_at: new Date().toISOString(),
          }),
        );
        if (updated.status === 'succeeded') {
          void loadPools(currentCursor);
        }
        return isTerminalPoolCreateStatus(updated.status) ? 'stop' : 'ok';
      } catch (err) {
        if (!silent) {
          msgApi.error(`查询建池进度失败：${formatUserFacingError(err)}`);
          return 'retry';
        }
        if (isPermanentPollError(err)) {
          setCreationPollStopped(true);
          setCreationPollWarning(`建池进度查询已停止：${formatUserFacingError(err)}`);
          return 'stop';
        }
        creationPollFailuresRef.current += 1;
        if (creationPollFailuresRef.current >= MAX_POOL_CREATE_POLL_FAILURES) {
          setCreationPollStopped(true);
          setCreationPollWarning(
            `建池进度连续查询失败，已暂停自动刷新。请稍后按原建池 UUID（${activeCreation.id}）手动查询进度，切勿重复创建。`,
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
    [activeCreation, currentCursor, getNamespaceForLibrary, loadPools, msgApi],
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

  const handleLookupPoolCreate = async (overrideSerial?: string, overrideUuid?: string) => {
    const targetSerial =
      overrideSerial ||
      lookupLibrarySerial ||
      selectedLibrarySerial ||
      (libraries.length === 1 ? libraries[0].library_serial : '');
    const targetUuid = (overrideUuid ?? lookupUuid).trim();
    if (!targetSerial) {
      setLookupError('请先选择所属物理带库');
      return;
    }
    if (!targetUuid) {
      setLookupError('请输入建池 UUID');
      return;
    }
    setLookupLoading(true);
    setLookupError(null);
    try {
      const ns = await getNamespaceForLibrary(targetSerial);
      if (!ns) {
        setLookupError('当前物理带库上下文未就绪，请稍后重试');
        return;
      }
      const res = await getPoolCreateStatus(
        targetSerial,
        ns,
        targetUuid,
        selectedLogicalLibrary,
      );
      setLookupResult(res);
      creationPollFailuresRef.current = 0;
      setCreationPollStopped(false);
      setCreationPollWarning(null);
      setActiveCreation(res);
      setSavedReceipts(
        savePoolCreateReceipt({
          id: res.id,
          name: res.name,
          library_serial: res.library_serial || targetSerial,
          logical_library: res.logical_library,
          status: res.status,
          created_at: new Date().toISOString(),
        }),
      );
      if (res.status === 'succeeded') {
        void loadPools(currentCursor);
      }
    } catch (err) {
      setLookupResult(null);
      setLookupError(formatUserFacingError(err));
    } finally {
      setLookupLoading(false);
    }
  };

  const handleWizardSubmit = async (params: {
    librarySerial: string;
    namespace: string;
    logicalLibrary?: string;
    payload: CreatePoolPayload;
  }) => {
    const { librarySerial, namespace: ns, logicalLibrary: ll, payload } = params;
    setCreateSubmitting(true);
    setCreateError(null);
    setActionError(null);
    const isTapeBacked = payload.tapes.length > 0;
    const statusPath = isTapeBacked
      ? `/libraries/${encodeURIComponent(librarySerial)}/admin/pool-create/${encodeURIComponent(payload.id)}`
      : `/libraries/${encodeURIComponent(librarySerial)}/admin/pools/${encodeURIComponent(payload.id)}`;

    // Save receipt immediately before submitting so even if timeout/reopen occurs, user can query by UUID without creating a 2nd pool (AC10)
    if (isTapeBacked) {
      setSavedReceipts(
        savePoolCreateReceipt({
          id: payload.id,
          name: payload.name,
          library_serial: librarySerial,
          logical_library: ll ?? null,
          status: 'submitted',
          created_at: new Date().toISOString(),
        }),
      );
    }

    try {
      const outcome = await submitManagedMutation<CreatePoolResponse>({
        operation: payload.id,
        librarySerial,
        namespace: ns,
        kind: isTapeBacked ? 'pool-create' : 'pool-create-empty',
        summary: isTapeBacked
          ? `创建磁带池 ${payload.name}（${payload.tapes.length} 盘磁带）`
          : `创建空磁带池 ${payload.name}`,
        method: 'POST',
        path: `/libraries/${encodeURIComponent(librarySerial)}/admin/pools`,
        body: payload,
        logicalLibrary: ll,
        statusPath,
      });

      if (outcome.outcome === 'unknown') {
        setCreateOpen(false);
        setActionError(
          `暂时无法确认建池结果，已保留原建池 UUID（${payload.id}）。请点击「按建池 UUID 查询进度」核对原任务，切勿重复发起第二个建池请求。`,
        );
        return;
      }

      setCreateOpen(false);
      if (isPoolCreateStatusResponse(outcome.data)) {
        creationPollFailuresRef.current = 0;
        setCreationPollStopped(false);
        setCreationPollWarning(null);
        setActiveCreation(outcome.data);
        setSavedReceipts(
          savePoolCreateReceipt({
            id: outcome.data.id,
            name: outcome.data.name,
            library_serial: outcome.data.library_serial || librarySerial,
            logical_library: outcome.data.logical_library,
            status: outcome.data.status,
            created_at: new Date().toISOString(),
          }),
        );
        if (outcome.data.status === 'succeeded') {
          msgApi.success(`磁带池 ${payload.name} 创建完成`);
          void loadPools(currentCursor);
        } else {
          msgApi.info(`已受理选带建池，建池 UUID：${payload.id}`);
        }
      } else {
        msgApi.success(`空磁带池 ${payload.name} 创建完成`);
        void loadPools(currentCursor);
      }
    } catch (err) {
      setCreateError(formatUserFacingError(err));
    } finally {
      setCreateSubmitting(false);
    }
  };

  const openDetailDrawer = async (pool: PoolRecord) => {
    setDetailPool(pool);
    setDetailOpen(true);
    setDetailTapes([]);
    setDetailError(null);
    setDetailTapesError(null);

    const ns = await getNamespaceForLibrary(pool.library_serial);
    if (!ns) {
      return;
    }

    setDetailLoading(true);
    setDetailTapesLoading(true);
    try {
      const detailRes = await getPool(
        pool.library_serial,
        ns,
        pool.id,
        pool.logical_library_id ?? selectedLogicalLibrary,
      );
      setDetailPool({
        ...pool,
        ...detailRes.pool,
        library_serial: detailRes.pool.library_serial || pool.library_serial,
      });
    } catch (err) {
      setDetailError(formatUserFacingError(err));
    } finally {
      setDetailLoading(false);
    }

    try {
      const tapesRes = await listPoolTapesSummary(pool.library_serial, ns, pool.id);
      const items = tapesRes.items ?? [];
      setDetailTapes(items);
      setStatsByPoolKey((prev) => ({
        ...prev,
        [getPoolKey(pool)]: computePoolCapacityStats(items),
      }));
    } catch (err) {
      setDetailTapes([]);
      setDetailTapesError(formatUserFacingError(err));
    } finally {
      setDetailTapesLoading(false);
    }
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

  const editDiffs: PoolDiffItem[] = useMemo(() => {
    if (!editingPool) {
      return [];
    }
    return computePoolDiff(editingPool, {
      name: editName,
      file_limit: editFileLimit,
      policy: {
        media_restriction: editMediaRestriction,
        mount_limit: editMountLimit,
        low_space_warning_enabled: editLowSpaceEnabled,
        low_space_warning_threshold: editLowSpaceThreshold,
        no_space_warning_enabled: editNoSpaceEnabled,
      },
    });
  }, [
    editingPool,
    editName,
    editFileLimit,
    editMediaRestriction,
    editMountLimit,
    editLowSpaceEnabled,
    editLowSpaceThreshold,
    editNoSpaceEnabled,
  ]);

  const handleSubmitEdit = async () => {
    if (!editingPool) {
      return;
    }
    if (editDiffs.length === 0) {
      setEditError('未检测到任何属性或策略变更');
      return;
    }
    const ns = await getNamespaceForLibrary(editingPool.library_serial);
    const activeEpoch = await getEpochForLibrary(editingPool.library_serial);
    if (!ns || activeEpoch === null) {
      setEditError('当前物理带库操作环境尚未就绪，请稍后重试');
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

    const llScope = editingPool.logical_library_id ?? selectedLogicalLibrary;
    const requestEnvelope = buildUpdatePoolRequest({
      library: editingPool.library_serial,
      namespace: ns,
      epoch: activeEpoch,
      poolId: editingPool.id,
      revision: editingPool.revision,
      patch,
      logicalLibrary: llScope || undefined,
    });

    setEditSubmitting(true);
    setEditError(null);
    try {
      const outcome = await submitManagedMutation<ManagementTask>({
        operation: requestEnvelope.operation,
        librarySerial: editingPool.library_serial,
        namespace: ns,
        epoch: activeEpoch,
        kind: 'pool',
        summary: `编辑磁带池 ${editingPool.name}`,
        method: 'PATCH',
        path: `/libraries/${encodeURIComponent(editingPool.library_serial)}/admin/pools/${encodeURIComponent(editingPool.id)}`,
        body: requestEnvelope,
        logicalLibrary: llScope || undefined,
      });

      if (outcome.outcome === 'confirmed') {
        msgApi.success('已提交磁带池修改任务，可前往任务中心查看进度');
      }
      setEditingPool(null);
    } catch (err) {
      setEditError(formatUserFacingError(err));
    } finally {
      setEditSubmitting(false);
    }
  };

  const getDeleteBlockReason = useCallback(
    (pool: PoolRecord): string | null => {
      const stats = statsByPoolKey[getPoolKey(pool)];
      if (stats && stats.memberCount > 0) {
        return `该磁带池当前仍有 ${stats.memberCount} 盘归属磁带，不允许直接删除；请先取消分配所有成员磁带。`;
      }
      const hasActiveTaskForPool = activeTasks.some((t) => {
        const change = t.request?.change;
        return (
          t.library_serial === pool.library_serial &&
          (change?.pool === pool.id || change?.id === pool.id)
        );
      });
      if (hasActiveTaskForPool) {
        return '该磁带池存在进行中的写入或管理任务，请等待任务完成后再尝试删除。';
      }
      return null;
    },
    [statsByPoolKey, activeTasks],
  );

  const handleConfirmDelete = async () => {
    if (!deletingPool) {
      return;
    }
    const blockReason = getDeleteBlockReason(deletingPool);
    if (blockReason) {
      setActionError(blockReason);
      setDeletingPool(null);
      return;
    }
    const ns = await getNamespaceForLibrary(deletingPool.library_serial);
    const activeEpoch = await getEpochForLibrary(deletingPool.library_serial);
    if (!ns || activeEpoch === null) {
      setActionError('当前物理带库操作环境尚未就绪，请稍后重试');
      return;
    }

    const llScope = deletingPool.logical_library_id ?? selectedLogicalLibrary;
    const requestEnvelope = buildDeletePoolRequest({
      library: deletingPool.library_serial,
      namespace: ns,
      epoch: activeEpoch,
      poolId: deletingPool.id,
      revision: deletingPool.revision,
      logicalLibrary: llScope || undefined,
    });

    setDeleteSubmitting(true);
    setActionError(null);
    try {
      const outcome = await submitManagedMutation<ManagementTask>({
        operation: requestEnvelope.operation,
        librarySerial: deletingPool.library_serial,
        namespace: ns,
        epoch: activeEpoch,
        kind: 'pool-delete',
        summary: `删除磁带池 ${deletingPool.name}`,
        method: 'DELETE',
        path: `/libraries/${encodeURIComponent(deletingPool.library_serial)}/admin/pools/${encodeURIComponent(deletingPool.id)}`,
        body: requestEnvelope,
        logicalLibrary: llScope || undefined,
      });
      if (outcome.outcome === 'confirmed') {
        msgApi.info('已提交删除磁带池任务，可前往任务中心查看进度');
      }
      setDeletingPool(null);
    } catch (err) {
      // Deletion failed: keep pool record in list and display error
      setActionError(`删除磁带池失败（原记录已保留）：${formatUserFacingError(err)}`);
      setDeletingPool(null);
    } finally {
      setDeleteSubmitting(false);
    }
  };

  const resolveLogicalLibraryLabel = useCallback(
    (pool: PoolRecord): string => {
      if (pool.logical_library_name) {
        return pool.logical_library_name;
      }
      if (pool.logical_library_id) {
        const match = logicalLibraries.find((ll) => ll.id === pool.logical_library_id);
        return match ? match.name : pool.logical_library_id;
      }
      const lib = libraries.find((l) => l.library_serial === pool.library_serial);
      if (lib && lib.logical_partitioning_enabled === false) {
        return '物理库直管';
      }
      return '物理库直管';
    },
    [logicalLibraries, libraries],
  );

  const filteredPools = useMemo(() => {
    const keyword = searchText.trim().toLowerCase();
    if (!keyword) {
      return pools;
    }
    return pools.filter(
      (p) =>
        p.name.toLowerCase().includes(keyword) ||
        p.id.toLowerCase().includes(keyword) ||
        p.library_serial.toLowerCase().includes(keyword),
    );
  }, [pools, searchText]);

  const columns: ColumnsType<PoolRecord> = useMemo(
    () => [
      {
        title: '名称',
        key: 'name',
        width: 210,
        render: (_, record) => (
          <Space direction="vertical" size={0}>
            <Button
              type="link"
              style={{ padding: 0, height: 'auto', fontWeight: 500 }}
              onClick={() => void openDetailDrawer(record)}
            >
              {record.name}
            </Button>
            <Typography.Text type="secondary" style={{ fontSize: 11 }}>
              <MonoText>{record.id.slice(0, 8)}…</MonoText>
            </Typography.Text>
          </Space>
        ),
      },
      {
        title: '所属物理库',
        key: 'library',
        width: 160,
        render: (_, record) => <span>{getLibraryDisplay(record.library_serial)}</span>,
      },
      {
        title: '逻辑库',
        key: 'logical_library',
        width: 140,
        render: (_, record) => {
          const label = resolveLogicalLibraryLabel(record);
          return label === '物理库直管' ? (
            <Tag color="default">物理库直管</Tag>
          ) : (
            <Tag color="geekblue">{label}</Tag>
          );
        },
      },
      {
        title: '成员盘数',
        key: 'memberCount',
        width: 100,
        render: (_, record) => {
          const stats = statsByPoolKey[getPoolKey(record)];
          return stats ? <span>{stats.memberCount} 盘</span> : <span>—</span>;
        },
      },
      {
        title: '有效容量覆盖率',
        key: 'coverage',
        width: 140,
        render: (_, record) => {
          const stats = statsByPoolKey[getPoolKey(record)];
          if (!stats) {
            return <span>—</span>;
          }
          return (
            <Tooltip
              title={
                stats.memberCount > 0
                  ? `已采集 ${stats.validCount}/${stats.memberCount} 盘有效容量，仅统计这 ${stats.validCount} 盘（不含清洗带）`
                  : '当前池内无数据带'
              }
            >
              <MonoText>{stats.coverageLabel}</MonoText>
            </Tooltip>
          );
        },
      },
      {
        title: `已用 / 剩余空间（${unit === 'binary' ? 'GiB/TiB' : 'GB/TB'}）`,
        key: 'capacity',
        width: 240,
        render: (_, record) => {
          const stats = statsByPoolKey[getPoolKey(record)];
          if (!stats || stats.validCount === 0) {
            return <Typography.Text type="secondary">—</Typography.Text>;
          }
          return (
            <Space direction="vertical" size={0}>
              <MonoText>
                已用 {formatCapacityDisplay(stats.totalUsed, unit)} / 总计{' '}
                {formatCapacityDisplay(stats.totalUsable, unit)}
              </MonoText>
              <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                剩余 {formatCapacityDisplay(stats.totalAvailable, unit)}
              </Typography.Text>
            </Space>
          );
        },
      },
      {
        title: '操作',
        key: 'actions',
        width: 200,
        render: (_, record) => {
          const deleteBlockReason = getDeleteBlockReason(record);
          return (
            <Space size={4}>
              <Button size="small" onClick={() => void openDetailDrawer(record)}>
                详情
              </Button>
              <Button
                size="small"
                disabled={isReadOnly}
                onClick={() => openEditDrawer(record)}
              >
                编辑
              </Button>
              <Tooltip title={deleteBlockReason ?? undefined}>
                <Button
                  size="small"
                  danger
                  disabled={isReadOnly || Boolean(deleteBlockReason)}
                  onClick={() => setDeletingPool(record)}
                >
                  删除
                </Button>
              </Tooltip>
            </Space>
          );
        },
      },
    ],
    [
      unit,
      isReadOnly,
      statsByPoolKey,
      getLibraryDisplay,
      resolveLogicalLibraryLabel,
      getDeleteBlockReason,
    ],
  );

  const detailRelatedTasks = useMemo(() => {
    if (!detailPool) {
      return [];
    }
    return trackedTasks.filter((t) => {
      const change = t.request?.change;
      return (
        t.library_serial === detailPool.library_serial &&
        (change?.id === detailPool.id || change?.pool === detailPool.id)
      );
    });
  }, [detailPool, trackedTasks]);

  const creationTapeColumns: ColumnsType<PoolCreatePreviewTape> = [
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
      render: (s: string) => {
        const meta = getPoolCreateStatusMeta(s);
        return <StatusPill tone={meta.tone}>{meta.label}</StatusPill>;
      },
    },
    {
      title: '说明',
      key: 'detail',
      render: (_, rec) => rec.detail || rec.reason || '—',
    },
  ];

  const handleLogicalLibraryChange = (value?: string) => {
    const nextLL = value || undefined;
    setSelectedLogicalLibrary(nextLL);
    setCursorStack([undefined]);
    setNextCursor(null);
  };

  const handleNextPage = () => {
    if (!nextCursor) {
      return;
    }
    setCursorStack((prev) => [...prev, nextCursor]);
  };

  const handlePrevPage = () => {
    if (cursorStack.length <= 1) {
      return;
    }
    setCursorStack((prev) => prev.slice(0, -1));
  };

  return (
    <Space direction="vertical" size={16} style={{ width: '100%' }}>
      {msgContextHolder}

      <PageHeaderBar
        title="磁带池"
        breadcrumbs={[{ title: '介质管理' }, { title: '磁带池' }]}
        subtitle="管理普通磁带池的成员、有效容量覆盖率与访问策略，并按 ID 查看多副本池关系"
        inventoryCollectedAt={
          activeLibrary?.inventory_collected_at ??
          activeLibrary?.inventory_observation?.observed_at ??
          null
        }
        inventoryState={activeLibrary?.inventory_state ?? null}
        pageRefreshedAt={pageRefreshedAt}
        refreshing={loading}
        onRefresh={() => void loadPools(currentCursor)}
        extra={
          <Space wrap>
            <Segmented
              value={unit}
              onChange={(val) => setUnit(val as CapacityUnit)}
              options={[
                { label: '十进制 (GB/TB)', value: 'decimal' },
                { label: '二进制 (GiB/TiB)', value: 'binary' },
              ]}
            />
            <Button
              icon={<SearchOutlined />}
              onClick={() => {
                setLookupLibrarySerial(
                  selectedLibrarySerial ||
                    (libraries.length === 1 ? libraries[0].library_serial : ''),
                );
                setLookupError(null);
                setLookupOpen(true);
              }}
            >
              按建池 UUID 查询进度
            </Button>
          </Space>
        }
        primaryAction={
          activeTab === 'standard' ? (
            <Button
              type="primary"
              icon={<PlusOutlined />}
              disabled={isReadOnly}
              onClick={() => {
                setCreateError(null);
                setCreateOpen(true);
              }}
            >
              创建磁带池
            </Button>
          ) : undefined
        }
      />

      <Card style={{ borderColor: '#e0e7ef', borderRadius: 6 }}>
        <Tabs
          activeKey={activeTab}
          onChange={(key) => setActiveTab(key as 'standard' | 'replicated')}
          items={[
            {
              key: 'standard',
              label: '普通磁带池',
              children: (
                <Space direction="vertical" size={14} style={{ width: '100%' }}>
                  {partialFailureInfo && (
                    <Alert
                      type="warning"
                      showIcon
                      message={`已获取 ${partialFailureInfo.loadedCount}/${partialFailureInfo.totalCount} 座带库，统计仅含已加载的带库`}
                      description={`加载失败的物理带库：${partialFailureInfo.failedSerials.map((s) => getLibraryDisplay(s)).join('、')}。`}
                      action={
                        <Button size="small" onClick={() => void loadPools(currentCursor)}>
                          重新加载
                        </Button>
                      }
                    />
                  )}

                  {activeCreation && (
                    <Card
                      size="small"
                      style={{ background: '#fafafa', borderColor: '#d9d9d9' }}
                      title={
                        <Space wrap>
                          <span>选带建池进度追踪：{activeCreation.name}</span>
                          <MonoText copyable>{activeCreation.id}</MonoText>
                          <StatusPill tone={getPoolCreateStatusMeta(activeCreation.status).tone}>
                            {getPoolCreateStatusMeta(activeCreation.status).label}
                          </StatusPill>
                        </Space>
                      }
                      extra={
                        <Space>
                          <Button
                            size="small"
                            icon={<ReloadOutlined />}
                            loading={creationRefreshing}
                            onClick={() => void refreshCreationStatus(false)}
                          >
                            刷新建池状态
                          </Button>
                          <Button size="small" onClick={() => setActiveCreation(null)}>
                            收起
                          </Button>
                        </Space>
                      }
                    >
                      <Space direction="vertical" size={10} style={{ width: '100%' }}>
                        {creationPollWarning && (
                          <Alert type="warning" showIcon message={creationPollWarning} />
                        )}
                        {activeCreation.detail && (
                          <Alert
                            type={
                              activeCreation.status === 'failed' ||
                              activeCreation.status === 'blocked'
                                ? 'error'
                                : 'info'
                            }
                            showIcon
                            message={activeCreation.detail}
                          />
                        )}
                        {activeCreation.tapes && activeCreation.tapes.length > 0 && (
                          <Table<PoolCreatePreviewTape>
                            rowKey="barcode"
                            size="small"
                            columns={creationTapeColumns}
                            dataSource={activeCreation.tapes}
                            pagination={false}
                          />
                        )}
                      </Space>
                    </Card>
                  )}

                  {/* Filter toolbar */}
                  <Space wrap size={10} style={{ width: '100%' }}>
                    <Select
                      aria-label="按物理带库筛选"
                      style={{ minWidth: 170 }}
                      value={selectedLibrary ?? ALL_LIBRARIES}
                      onChange={(val) => selectLibrary(val)}
                      options={[
                        { value: ALL_LIBRARIES, label: '全部物理带库' },
                        ...libraries.map((lib) => ({
                          value: lib.library_serial,
                          label: getLibraryDisplay(lib.library_serial),
                        })),
                      ]}
                    />
                    <Select
                      aria-label="按逻辑带库筛选"
                      allowClear
                      style={{ minWidth: 170 }}
                      value={selectedLogicalLibrary}
                      disabled={isAllLibraries}
                      placeholder={
                        logicalLibraries.length > 0 ? '全部逻辑带库' : '物理库直管（无逻辑划分）'
                      }
                      onChange={handleLogicalLibraryChange}
                      options={logicalLibraries.map((ll) => ({
                        value: ll.id,
                        label: ll.name,
                      }))}
                    />
                    <Input
                      allowClear
                      aria-label="搜索磁带池"
                      style={{ width: 240 }}
                      value={searchText}
                      onChange={(e) => setSearchText(e.target.value)}
                      placeholder="搜索磁带池名称或 UUID..."
                    />
                  </Space>

                  {error && (
                    <Alert
                      type="error"
                      showIcon
                      message="加载磁带池列表失败"
                      description={error}
                      closable
                      onClose={() => setError(null)}
                    />
                  )}

                  {actionError && (
                    <Alert
                      type="error"
                      showIcon
                      message="磁带池操作提示"
                      description={actionError}
                      closable
                      onClose={() => setActionError(null)}
                    />
                  )}

                  <Table<PoolRecord>
                    rowKey={(record) => getPoolKey(record)}
                    columns={columns}
                    dataSource={filteredPools}
                    loading={loading}
                    pagination={false}
                    size="middle"
                    scroll={{ x: 1120 }}
                    locale={{
                      emptyText: loading ? '正在加载磁带池…' : '当前范围内暂无普通磁带池',
                    }}
                  />

                  <div
                    style={{
                      display: 'flex',
                      justifyContent: 'space-between',
                      alignItems: 'center',
                      paddingTop: 4,
                    }}
                  >
                    <Typography.Text type="secondary">
                      当前显示 {filteredPools.length} / {pools.length} 个普通磁带池
                      {!isAllLibraries ? `（第 ${cursorStack.length} 页）` : '（跨库汇总视图）'}
                    </Typography.Text>
                    {!isAllLibraries && (
                      <Space>
                        <Button
                          disabled={cursorStack.length <= 1 || loading}
                          onClick={handlePrevPage}
                        >
                          上一页
                        </Button>
                        <Button disabled={!nextCursor || loading} onClick={handleNextPage}>
                          下一页
                        </Button>
                      </Space>
                    )}
                  </div>
                </Space>
              ),
            },
            {
              key: 'replicated',
              label: '多副本池',
              children: (
                <ReplicatedPoolsTab
                  libraries={libraries}
                  selectedLibrarySerial={selectedLibrarySerial}
                />
              ),
            },
          ]}
        />
      </Card>

      {/* Detail Drawer */}
      <PoolDetailDrawer
        open={detailOpen}
        pool={detailPool}
        libraryDisplayName={detailPool ? getLibraryDisplay(detailPool.library_serial) : undefined}
        logicalLibraryLabel={detailPool ? resolveLogicalLibraryLabel(detailPool) : '物理库直管'}
        capacityStats={detailPool ? (statsByPoolKey[getPoolKey(detailPool)] ?? null) : null}
        unit={unit}
        loading={detailLoading}
        error={detailError}
        tapes={detailTapes}
        tapesLoading={detailTapesLoading}
        tapesError={detailTapesError}
        relatedTasks={detailRelatedTasks}
        onClose={() => setDetailOpen(false)}
      />

      {/* 5-Step Creation Wizard Drawer */}
      <PoolCreateWizardDrawer
        open={createOpen}
        libraries={libraries}
        initialLibrarySerial={selectedLibrarySerial}
        initialLogicalLibrary={selectedLogicalLibrary}
        getNamespaceForLibrary={getNamespaceForLibrary}
        submitting={createSubmitting}
        submitError={createError}
        onClose={() => setCreateOpen(false)}
        onSubmit={handleWizardSubmit}
      />

      {/* Lookup Pool Create by UUID Drawer (AC10) */}
      <Drawer
        open={lookupOpen}
        onClose={() => setLookupOpen(false)}
        width={580}
        destroyOnHidden
        title="按建池 UUID 查询进度"
      >
        <Space direction="vertical" size={16} style={{ width: '100%' }}>
          <Alert
            type="info"
            showIcon
            message="超时或页面重开后请按原建池 UUID 回看进度"
            description="使用原建池 UUID 查询执行状态，不会发起第二个建池请求。"
          />
          <div>
            <Typography.Text strong style={{ display: 'block', marginBottom: 6 }}>
              所属物理带库
            </Typography.Text>
            <Select
              aria-label="选择查询物理带库"
              style={{ width: '100%' }}
              value={lookupLibrarySerial || undefined}
              placeholder="请选择物理带库"
              onChange={(val) => setLookupLibrarySerial(val)}
              options={libraries.map((lib) => ({
                value: lib.library_serial,
                label: getLibraryDisplay(lib.library_serial),
              }))}
            />
          </div>
          <Space style={{ width: '100%' }}>
            <Input
              aria-label="输入建池 UUID"
              style={{ width: 380 }}
              value={lookupUuid}
              onChange={(e) => setLookupUuid(e.target.value)}
              onPressEnter={() => void handleLookupPoolCreate()}
              placeholder="请输入原建池 UUID"
            />
            <Button
              type="primary"
              loading={lookupLoading}
              onClick={() => void handleLookupPoolCreate()}
            >
              查询进度
            </Button>
          </Space>

          {lookupError && <Alert type="error" showIcon message={lookupError} />}

          {lookupResult && (
            <Descriptions bordered size="small" column={1} title="查询结果">
              <Descriptions.Item label="建池 UUID">
                <MonoText copyable>{lookupResult.id}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="磁带池名称">{lookupResult.name}</Descriptions.Item>
              <Descriptions.Item label="当前状态">
                <StatusPill tone={getPoolCreateStatusMeta(lookupResult.status).tone}>
                  {getPoolCreateStatusMeta(lookupResult.status).label}
                </StatusPill>
              </Descriptions.Item>
              {lookupResult.detail && (
                <Descriptions.Item label="详情说明">{lookupResult.detail}</Descriptions.Item>
              )}
            </Descriptions>
          )}

          {savedReceipts.length > 0 && (
            <div>
              <Typography.Text strong style={{ display: 'block', marginBottom: 8 }}>
                本会话已提交的建池回执（点击快速查询）
              </Typography.Text>
              <Space direction="vertical" size={6} style={{ width: '100%' }}>
                {savedReceipts.map((rec) => (
                  <Card key={rec.id} size="small">
                    <div
                      style={{
                        display: 'flex',
                        justifyContent: 'space-between',
                        alignItems: 'center',
                        gap: 8,
                      }}
                    >
                      <Space direction="vertical" size={0}>
                        <Typography.Text strong>{rec.name}</Typography.Text>
                        <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                          {getLibraryDisplay(rec.library_serial)} · <MonoText>{rec.id}</MonoText>
                        </Typography.Text>
                      </Space>
                      <Button
                        size="small"
                        onClick={() => {
                          setLookupLibrarySerial(rec.library_serial);
                          setLookupUuid(rec.id);
                          void handleLookupPoolCreate(rec.library_serial, rec.id);
                        }}
                      >
                        查询进度
                      </Button>
                    </div>
                  </Card>
                ))}
              </Space>
            </div>
          )}
        </Space>
      </Drawer>

      {/* Edit Pool Policy Drawer (with Change Diff Preview) */}
      <Drawer
        open={Boolean(editingPool)}
        onClose={() => setEditingPool(null)}
        width={560}
        destroyOnHidden
        title={
          <Space>
            <span>编辑磁带池</span>
            {editingPool && <Tag color="blue">{editingPool.name}</Tag>}
          </Space>
        }
        footer={
          <Space style={{ float: 'right' }}>
            <Button onClick={() => setEditingPool(null)} disabled={editSubmitting}>
              取消
            </Button>
            <Button
              type="primary"
              loading={editSubmitting}
              disabled={editDiffs.length === 0}
              onClick={() => void handleSubmitEdit()}
            >
              确认修改
            </Button>
          </Space>
        }
      >
        {editingPool && (
          <Space direction="vertical" size={14} style={{ width: '100%' }}>
            {editError && <Alert type="error" showIcon message={editError} />}

            <div>
              <Typography.Text strong style={{ display: 'block', marginBottom: 6 }}>
                磁带池名称
              </Typography.Text>
              <Input
                aria-label="编辑磁带池名称"
                value={editName}
                onChange={(e) => setEditName(e.target.value)}
              />
            </div>
            <div>
              <Typography.Text strong style={{ display: 'block', marginBottom: 6 }}>
                文件上限
              </Typography.Text>
              <InputNumber
                aria-label="编辑文件上限"
                style={{ width: '100%' }}
                min={1}
                value={editFileLimit}
                onChange={(v) => setEditFileLimit(Number(v ?? editingPool.file_limit))}
              />
            </div>
            <div>
              <Typography.Text strong style={{ display: 'block', marginBottom: 6 }}>
                介质限制
              </Typography.Text>
              <Input
                aria-label="编辑介质限制"
                value={editMediaRestriction}
                onChange={(e) => setEditMediaRestriction(e.target.value)}
              />
            </div>
            <div>
              <Typography.Text strong style={{ display: 'block', marginBottom: 6 }}>
                挂载限制
              </Typography.Text>
              <InputNumber
                aria-label="编辑挂载限制"
                style={{ width: '100%' }}
                min={0}
                value={editMountLimit}
                onChange={(v) => setEditMountLimit(Number(v ?? 0))}
              />
            </div>
            <Space size={20} wrap>
              <Space>
                <Switch checked={editLowSpaceEnabled} onChange={setEditLowSpaceEnabled} />
                <span>低空间提醒</span>
              </Space>
              <Space>
                <span>阈值 (GiB)：</span>
                <InputNumber
                  min={0}
                  disabled={!editLowSpaceEnabled}
                  value={editLowSpaceThreshold}
                  onChange={(v) => setEditLowSpaceThreshold(Number(v ?? 0))}
                />
              </Space>
              <Space>
                <Switch checked={editNoSpaceEnabled} onChange={setEditNoSpaceEnabled} />
                <span>无空间提醒</span>
              </Space>
            </Space>

            <div>
              <Typography.Text strong style={{ display: 'block', marginBottom: 8 }}>
                变更差异预览
              </Typography.Text>
              {editDiffs.length === 0 ? (
                <Typography.Text type="secondary">尚未修改任何配置项</Typography.Text>
              ) : (
                <Table<PoolDiffItem>
                  rowKey="field"
                  size="small"
                  pagination={false}
                  dataSource={editDiffs}
                  columns={[
                    { title: '配置项', dataIndex: 'label', key: 'label' },
                    { title: '原值', dataIndex: 'before', key: 'before' },
                    {
                      title: '修改后',
                      dataIndex: 'after',
                      key: 'after',
                      render: (v: string) => <Typography.Text strong>{v}</Typography.Text>,
                    },
                  ]}
                />
              )}
            </div>
          </Space>
        )}
      </Drawer>

      {/* Delete Pool Confirmation Modal */}
      <Modal
        open={Boolean(deletingPool)}
        title={`确认删除磁带池：${deletingPool?.name ?? ''}`}
        okText="确认删除"
        cancelText="取消"
        okButtonProps={{ danger: true, loading: deleteSubmitting }}
        cancelButtonProps={{ disabled: deleteSubmitting }}
        onOk={() => void handleConfirmDelete()}
        onCancel={() => setDeletingPool(null)}
        destroyOnHidden
      >
        {deletingPool && (
          <Space direction="vertical" size={12} style={{ width: '100%' }}>
            <Alert
              type="warning"
              showIcon
              message="删除前将核对成员与写入状态"
              description="仅允许删除不含归属磁带且无活动写入的空磁带池。若删除失败，原磁带池记录将保留在列表中。"
            />
            <Descriptions bordered size="small" column={1}>
              <Descriptions.Item label="所属物理带库">
                {getLibraryDisplay(deletingPool.library_serial)}
              </Descriptions.Item>
              <Descriptions.Item label="磁带池名称">{deletingPool.name}</Descriptions.Item>
              <Descriptions.Item label="磁带池 UUID">
                <MonoText>{deletingPool.id}</MonoText>
              </Descriptions.Item>
            </Descriptions>
          </Space>
        )}
      </Modal>
    </Space>
  );
};

export default PoolsPage;
