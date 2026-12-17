import { mockMode } from '@/services/mockMode';
import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  Alert,
  Button,
  Card,
  Descriptions,
  Divider,
  Drawer,
  Dropdown,
  Empty,
  Form,
  Input,
  Space,
  Spin,
  Table,
  Tabs,
  Tag,
  Typography,
} from 'antd';
import type { MenuProps } from 'antd';
import type { ColumnsType } from 'antd/es/table';
import {
  DeleteOutlined,
  DownOutlined,
  ExportOutlined,
  EyeOutlined,
  ImportOutlined,
  PlusOutlined,
  ReloadOutlined,
  RightOutlined,
  SearchOutlined,
  SyncOutlined,
} from '@ant-design/icons';
import { DestructiveConfirmModal } from '@/components/DestructiveConfirmModal';
import { MonoText } from '@/components/MonoText';
import { PageHeaderBar, formatDisplayTime } from '@/components/PageHeaderBar';
import { StatusPill } from '@/components/StatusPill';
import type { StatusPillTone } from '@/components/StatusPill';
import { ALL_LIBRARIES, useLibraryContext } from '@/context/LibraryContext';
import { useTaskTracker } from '@/context/TaskTrackerContext';
import { fetchLibraryContext } from '@/services/api';
import { listDrives } from '@/services/drivesApi';
import type { DriveItem } from '@/services/drivesApi';
import { formatUserFacingError } from '@/services/http';
import {
  buildRescanRequest,
  extractRobotMedia,
  extractSharedIeSlots,
  extractStorageSlots,
  getLibraryDetail,
  getLibraryDisplayName,
  getLibraryHandoff,
  handoffPath,
  isSlotLayoutComplete,
  rescanLibraryPath,
  resolveInventoryCollectedAt,
  resolveInventoryState,
} from '@/services/librariesApi';
import type {
  LibraryDetailResponse,
  LibraryHandoff,
  LibraryHandoffPhase,
} from '@/services/librariesApi';
import { listLogicalLibraries } from '@/services/logicalLibrariesApi';
import type { LogicalLibraryRecord } from '@/services/logicalLibrariesApi';
import {
  formatCapacityBytes,
  listLibraryTapes,
  resolveTapePoolName,
} from '@/services/tapesApi';
import type { EnrichedTape } from '@/services/tapesApi';
import { generateOperationUuid, listTasks } from '@/services/tasksApi';
import type { ManagementTask, ManagementTaskStatus } from '@/services/tasksApi';
import type { InventoryState, LibraryContextResponse, LibrarySummary } from '@/services/types';
import { AddLibraryDrawer, LibraryReviewDrawer, formatVendorModel } from './LibraryMembership';
import { LibrarySlotViewTab } from './LibrarySlotViewTab';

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

function handoffPhaseMeta(phase: LibraryHandoffPhase): { tone: StatusPillTone; label: string } {
  switch (phase) {
    case 'online':
      return { tone: 'ok', label: '在线' };
    case 'releasing':
      return { tone: 'warning', label: '交还中' };
    case 'released':
      return { tone: 'neutral', label: '已交还' };
    case 'loading':
      return { tone: 'warning', label: '接管中' };
    case 'blocked':
      return { tone: 'error', label: '已阻塞' };
    case 'failed':
      return { tone: 'error', label: '失败' };
    default:
      return { tone: 'neutral', label: '状态未知' };
  }
}

const DRIVE_SERVICE_LABELS: Record<string, { label: string; tone: StatusPillTone }> = {
  idle: { label: '空闲', tone: 'ok' },
  ready: { label: '就绪', tone: 'ok' },
  recovering: { label: '恢复中', tone: 'warning' },
  unavailable: { label: '不可用', tone: 'error' },
};

const TASK_STATUS_LABELS: Record<ManagementTaskStatus, { label: string; tone: StatusPillTone }> = {
  queued: { label: '排队中', tone: 'neutral' },
  running: { label: '执行中', tone: 'warning' },
  succeeded: { label: '成功', tone: 'ok' },
  failed: { label: '失败', tone: 'error' },
  cancelled: { label: '已取消', tone: 'neutral' },
};

const TASK_KIND_LABELS: Record<string, string> = {
  'library-rescan': '重新盘点',
  'media-move': '磁带位置移动',
  'media-assign': '初始化并分配',
  'media-import': '导入已有数据',
  'media-unassign': '取消分配',
  'media-validate': '校验磁带',
  'media-online': '上线磁带',
  'media-reclaim': '空间回收',
  tape: '更新磁带状态',
  pool: '更新存储池',
  'pool-delete': '删除存储池',
};

function formatTapePresence(presence?: string | null): string {
  switch (presence) {
    case 'observed':
      return '已发现';
    case 'not_observed':
      return '本次未发现';
    case 'unknown':
      return '库存未知';
    default:
      return '已发现';
  }
}

function formatTapeLocation(tape: EnrichedTape): string {
  const loc = tape.location as Record<string, unknown> | null | undefined;
  const kind = (typeof loc?.kind === 'string' ? loc.kind : tape.location_kind) ?? '';
  const slotNum =
    typeof loc?.slot_number === 'number'
      ? loc.slot_number
      : typeof loc?.address === 'number'
        ? loc.address
        : tape.address;
  if (kind === 'shared_ie' || kind === 'ieslot') {
    return slotNum !== null && slotNum !== undefined
      ? `运维槽位 · ${String(slotNum).padStart(2, '0')}`
      : '运维槽位';
  }
  if (kind === 'drive') {
    const drv = typeof loc?.drive_serial === 'string' ? loc.drive_serial : '';
    return drv ? `驱动器 · ${drv}` : '驱动器';
  }
  if (kind === 'slot' || kind === 'homeslot') {
    return slotNum !== null && slotNum !== undefined ? `存储槽 ${slotNum}` : '存储槽';
  }
  if (kind === 'robot') {
    return '机械手';
  }
  if (typeof loc?.label === 'string' && loc.label) {
    return loc.label;
  }
  return '—';
}

const LibrariesPage: React.FC = () => {
  const {
    libraries,
    pendingLibraries,
    selectedLibrary,
    selectLibrary,
    ready,
    activeLibrary,
    libraryContext,
    contextsByLibrary,
    namespace: activeNamespace,
    epoch: activeEpoch,
    isReadOnly,
    loading,
    pageRefreshedAt,
    refreshAll,
    navigateWithScope,
  } = useLibraryContext();
  const { checkIntentStatus, pendingIntents, submitManagedMutation, subscribeTaskTerminal } = useTaskTracker();

  const [pageError, setPageError] = useState<string | null>(null);
  const [pageNotice, setPageNotice] = useState<{
    type: 'info' | 'warning' | 'success';
    message: string;
    description?: string;
  } | null>(null);

  // Per-library cached context, latest handoff receipt, and last release operation UUID
  const [contextCache, setContextCache] = useState<Record<string, LibraryContextResponse>>({});
  const [handoffByLibrary, setHandoffByLibrary] = useState<Record<string, LibraryHandoff>>({});
  const [lastReleaseByLibrary, setLastReleaseByLibrary] = useState<Record<string, string>>({});

  // Detail Drawer state
  const [detailSerial, setDetailSerial] = useState<string | null>(null);
  const [detailTab, setDetailTab] = useState<string>('basic');
  const [detailData, setDetailData] = useState<LibraryDetailResponse | null>(null);
  const [detailDrives, setDetailDrives] = useState<DriveItem[]>([]);
  const [detailTapes, setDetailTapes] = useState<EnrichedTape[]>([]);
  const [detailLogicalLibraries, setDetailLogicalLibraries] = useState<LogicalLibraryRecord[]>([]);
  const [detailTasks, setDetailTasks] = useState<ManagementTask[]>([]);
  const [detailLoading, setDetailLoading] = useState(false);
  const [detailError, setDetailError] = useState<string | null>(null);
  const detailReqSeqRef = useRef<number>(0);
  const detailAbortRef = useRef<AbortController | null>(null);

  // Rescan loading state per serial
  const [rescanLoadingSerial, setRescanLoadingSerial] = useState<string | null>(null);

  // Release DestructiveConfirmModal state
  const [releaseTarget, setReleaseTarget] = useState<LibrarySummary | null>(null);
  const [releaseSubmitting, setReleaseSubmitting] = useState(false);

  // Acquire Drawer state
  const [acquireTarget, setAcquireTarget] = useState<LibrarySummary | null>(null);
  const [acquireReleaseUuid, setAcquireReleaseUuid] = useState('');
  const [acquireSubmitting, setAcquireSubmitting] = useState(false);
  const [acquireError, setAcquireError] = useState<string | null>(null);

  // Handoff Status Lookup Drawer state
  const [statusTarget, setStatusTarget] = useState<LibrarySummary | null>(null);
  const lookupSeq = useRef(0);
  const lookupAbort = useRef<AbortController | null>(null);
  useEffect(() => () => lookupAbort.current?.abort(), []);
  const [lookupOperation, setLookupOperation] = useState('');
  const [lookupResult, setLookupResult] = useState<LibraryHandoff | null>(null);
  const [lookupLoading, setLookupLoading] = useState(false);
  const [lookupError, setLookupError] = useState<string | null>(null);

  const [adding, setAdding] = useState(false);
  const [review, setReview] = useState<{ library: LibrarySummary; details: boolean } | null>(null);
  const managed = useMemo(() => [...libraries, ...(pendingLibraries ?? [])], [libraries, pendingLibraries]);
  const scopedLibraries = useMemo(
    () => (activeLibrary ? [activeLibrary] : managed),
    [activeLibrary, managed],
  );

  const addLibraryButton = (
    <Button type="primary" disabled={isReadOnly} aria-label="添加物理带库" icon={<PlusOutlined />} onClick={() => setAdding(true)}>
      添加物理带库
    </Button>
  );

  const headerInventoryMeta = useMemo<{
    collectedAt: string | null;
    state: InventoryState | null;
  }>(() => {
    if (scopedLibraries.length === 0) {
      return { collectedAt: null, state: null };
    }
    let collectedCount = 0;
    let anyStale = false;
    let latestMs = -1;
    let latestIso: string | null = null;

    for (const lib of scopedLibraries) {
      const st = resolveInventoryState(lib);
      if (st !== 'uncollected') {
        collectedCount += 1;
        if (st === 'stale') {
          anyStale = true;
        }
        const iso = resolveInventoryCollectedAt(lib);
        if (iso) {
          const ms = Date.parse(iso);
          if (Number.isFinite(ms) && ms > latestMs) {
            latestMs = ms;
            latestIso = iso;
          } else if (!latestIso) {
            latestIso = iso;
          }
        }
      }
    }

    if (collectedCount === 0) {
      return { collectedAt: null, state: 'uncollected' };
    }
    return {
      collectedAt: latestIso,
      state: anyStale ? 'stale' : 'current',
    };
  }, [scopedLibraries]);

  const resolveLibraryContext = useCallback(
    async (record: LibrarySummary): Promise<{ namespace: string; epoch: number }> => {
      if (
        record.library_serial === selectedLibrary &&
        activeNamespace &&
        activeEpoch !== null
      ) {
        return { namespace: activeNamespace, epoch: activeEpoch };
      }
      const cached =
        contextCache[record.library_serial] ?? contextsByLibrary[record.library_serial];
      if (cached) {
        return { namespace: cached.namespace, epoch: cached.window.accepting };
      }
      const fetched = await fetchLibraryContext(record.library_serial);
      setContextCache((prev) => ({ ...prev, [record.library_serial]: fetched }));
      return { namespace: fetched.namespace, epoch: fetched.window.accepting };
    },
    [activeEpoch, activeNamespace, contextCache, contextsByLibrary, selectedLibrary],
  );

  const resolveNamespace = useCallback(
    async (record: LibrarySummary): Promise<string> => {
      if (record.library_serial === selectedLibrary && activeNamespace) {
        return activeNamespace;
      }
      if (record.namespace) {
        return record.namespace;
      }
      const ctx = await resolveLibraryContext(record);
      return ctx.namespace;
    },
    [activeNamespace, resolveLibraryContext, selectedLibrary],
  );

  const recordHandoffReceipt = useCallback((receipt: LibraryHandoff) => {
    setHandoffByLibrary((prev) => ({
      ...prev,
      [receipt.library_serial]: receipt,
    }));
    if (receipt.release) {
      setLastReleaseByLibrary((prev) => ({
        ...prev,
        [receipt.library_serial]: receipt.release!,
      }));
    } else if (receipt.phase === 'releasing' || receipt.phase === 'released') {
      setLastReleaseByLibrary((prev) => ({
        ...prev,
        [receipt.library_serial]: receipt.operation,
      }));
    }
  }, []);

  const loadDetail = useCallback(
    async (record: LibrarySummary, initialTab?: string) => {
      if (record.registration_pending) {
        setReview({ library: record, details: true });
        return;
      }
      detailAbortRef.current?.abort();
      const controller = new AbortController();
      detailAbortRef.current = controller;
      const seq = detailReqSeqRef.current + 1;
      detailReqSeqRef.current = seq;

      setDetailSerial(record.library_serial);
      if (initialTab) {
        setDetailTab(initialTab);
      }
      setDetailData(null);
      setDetailDrives([]);
      setDetailTapes([]);
      setDetailLogicalLibraries([]);
      setDetailTasks([]);
      setDetailError(null);
      setDetailLoading(true);

      try {
        const ctx =
          record.library_serial === selectedLibrary && libraryContext
            ? libraryContext
            : contextCache[record.library_serial] ??
              contextsByLibrary[record.library_serial] ??
              (await fetchLibraryContext(record.library_serial, controller.signal));

        if (detailReqSeqRef.current !== seq) {
          return;
        }
        setContextCache((prev) => ({ ...prev, [record.library_serial]: ctx }));

        const detail = await getLibraryDetail(
          record.library_serial,
          ctx.namespace,
          controller.signal,
        );
        if (detailReqSeqRef.current !== seq) {
          return;
        }
        setDetailData(detail);
        if (detail.library.handoff) {
          recordHandoffReceipt(detail.library.handoff);
        }

        const [drivesRes, tapesRes, logicalRes, tasksRes] = await Promise.allSettled([
          listDrives(record.library_serial, ctx.namespace, undefined, controller.signal),
          listLibraryTapes(record.library_serial, ctx.namespace, {
            limit: 100,
            signal: controller.signal,
          }),
          listLogicalLibraries(record.library_serial, ctx.namespace, controller.signal),
          listTasks(record.library_serial, ctx.namespace, undefined, 20, controller.signal),
        ]);

        if (detailReqSeqRef.current !== seq) {
          return;
        }

        if (drivesRes.status === 'fulfilled' && Array.isArray(drivesRes.value.items)) {
          setDetailDrives(drivesRes.value.items);
        }
        if (tapesRes.status === 'fulfilled' && Array.isArray(tapesRes.value.items)) {
          setDetailTapes(tapesRes.value.items);
        }
        if (logicalRes.status === 'fulfilled' && Array.isArray(logicalRes.value.items)) {
          setDetailLogicalLibraries(logicalRes.value.items);
        }
        if (tasksRes.status === 'fulfilled' && Array.isArray(tasksRes.value.items)) {
          setDetailTasks(tasksRes.value.items);
        }
      } catch (err) {
        if (detailReqSeqRef.current !== seq || isAbortError(err)) {
          return;
        }
        setDetailError(formatUserFacingError(err));
      } finally {
        if (detailReqSeqRef.current === seq) {
          setDetailLoading(false);
        }
      }
    },
    [contextCache, contextsByLibrary, libraryContext, recordHandoffReceipt, selectedLibrary],
  );

  useEffect(() => {
    return () => {
      detailAbortRef.current?.abort();
    };
  }, []);

  useEffect(() => {
    return subscribeTaskTerminal((task) => {
      if (task.request?.change?.kind === 'library-rescan') {
        void refreshAll();
        if (detailSerial && detailSerial === task.library_serial) {
          const matched = libraries.find((item) => item.library_serial === detailSerial);
          if (matched) {
            void loadDetail(matched);
          }
        }
      }
    });
  }, [detailSerial, libraries, loadDetail, refreshAll, subscribeTaskTerminal]);

  const handleRescan = useCallback(
    async (record: LibrarySummary) => {
      setPageError(null);
      setPageNotice(null);
      setRescanLoadingSerial(record.library_serial);
      try {
        const { namespace, epoch } = await resolveLibraryContext(record);
        const operation = generateOperationUuid();
        const request = buildRescanRequest(record.library_serial, namespace, epoch, operation);
        const outcome = await submitManagedMutation<ManagementTask>({
          operation,
          librarySerial: record.library_serial,
          namespace,
          epoch,
          kind: 'library-rescan',
          summary: `物理带库重新盘点 (${getLibraryDisplayName(record)})`,
          method: 'POST',
          path: rescanLibraryPath(record.library_serial),
          statusPath: `/libraries/${encodeURIComponent(record.library_serial)}/admin/tasks/${epoch}/${encodeURIComponent(operation)}`,
          body: request,
        });

        if (outcome.outcome === 'confirmed') {
          setPageNotice({
            type: 'info',
            message: `已提交重新盘点任务（${getLibraryDisplayName(record)}）`,
            description: `任务编号：${outcome.data.operation}，可前往「任务中心」查看进度。`,
          });
        } else {
          setPageNotice({
            type: 'warning',
            message: `暂时无法确认重新盘点结果，请查看原任务（${getLibraryDisplayName(record)}）`,
            description: `原任务编号：${outcome.intent.operation}。已保留为待核对意图，请勿重复提交。`,
          });
        }
      } catch (err) {
        setPageError(formatUserFacingError(err));
      } finally {
        setRescanLoadingSerial(null);
      }
    },
    [resolveLibraryContext, submitManagedMutation],
  );

  const handleConfirmRelease = useCallback(async () => {
    if (!releaseTarget) {
      return;
    }
    const target = releaseTarget;
    setPageError(null);
    setPageNotice(null);
    setReleaseSubmitting(true);
    try {
      const namespace = await resolveNamespace(target);
      const operation = generateOperationUuid();
      const path = handoffPath(target.library_serial, operation);
      const outcome = await submitManagedMutation<LibraryHandoff>({
        operation,
        librarySerial: target.library_serial,
        namespace,
        kind: 'library-handoff-release',
        summary: `整库交还 (${getLibraryDisplayName(target)})`,
        method: 'PUT',
        path,
        statusPath: path,
        body: { action: 'release' },
      });

      setReleaseTarget(null);

      if (outcome.outcome === 'confirmed') {
        recordHandoffReceipt(outcome.data);
        setStatusTarget(target);
        setLookupOperation(outcome.data.operation);
        setLookupResult(outcome.data);
        setLookupError(null);
      } else {
        setPageNotice({
          type: 'warning',
          message: `暂时无法确认整库交还结果，请查看原回执（${getLibraryDisplayName(target)}）`,
          description: `原操作编号：${outcome.intent.operation}。刷新后仍可凭此编号查询交还状态。`,
        });
      }
    } catch (err) {
      setReleaseTarget(null);
      setPageError(formatUserFacingError(err));
    } finally {
      setReleaseSubmitting(false);
    }
  }, [recordHandoffReceipt, releaseTarget, resolveNamespace, submitManagedMutation]);

  const openAcquireDrawer = useCallback(
    (record: LibrarySummary) => {
      const knownRelease =
        lastReleaseByLibrary[record.library_serial] ??
        handoffByLibrary[record.library_serial]?.release ??
        (handoffByLibrary[record.library_serial]?.phase === 'released' ||
        handoffByLibrary[record.library_serial]?.phase === 'releasing'
          ? handoffByLibrary[record.library_serial]?.operation
          : '') ??
        '';
      setAcquireTarget(record);
      setAcquireReleaseUuid(knownRelease);
      setAcquireError(null);
    },
    [handoffByLibrary, lastReleaseByLibrary],
  );

  const handleSubmitAcquire = useCallback(async () => {
    if (!acquireTarget) {
      return;
    }
    const trimmedRelease = acquireReleaseUuid.trim();
    if (!trimmedRelease) {
      setAcquireError('请输入原交还回执编号');
      return;
    }
    const target = acquireTarget;
    setAcquireError(null);
    setPageError(null);
    setPageNotice(null);
    setAcquireSubmitting(true);
    try {
      const namespace = await resolveNamespace(target);
      const blocked = [lookupResult, handoffByLibrary[target.library_serial]].find((row) =>
        row?.phase === 'blocked' && row.library_serial === target.library_serial &&
        row.namespace === namespace && row.release === trimmedRelease);
      const pending = pendingIntents.find((intent) => {
        if (intent.kind !== 'library-handoff-acquire' ||
            intent.librarySerial !== target.library_serial || intent.namespace !== namespace) return false;
        try {
          return JSON.parse(intent.body).release === trimmedRelease;
        } catch {
          return false;
        }
      });
      const operation = blocked?.operation ?? pending?.operation ?? generateOperationUuid();
      const path = handoffPath(target.library_serial, operation);
      const outcome = await submitManagedMutation<LibraryHandoff>({
        operation,
        librarySerial: target.library_serial,
        namespace,
        kind: 'library-handoff-acquire',
        summary: `重新接管 (${getLibraryDisplayName(target)})`,
        method: 'PUT',
        path,
        statusPath: path,
        body: { action: 'acquire', release: trimmedRelease },
      });

      if (outcome.outcome === 'confirmed') {
        recordHandoffReceipt(outcome.data);
        setAcquireTarget(null);
        setStatusTarget(target);
        setLookupOperation(outcome.data.operation);
        setLookupResult(outcome.data);
        setLookupError(null);
      } else {
        setAcquireTarget(null);
        setPageNotice({
          type: 'warning',
          message: `暂时无法确认重新接管结果，请查看原回执（${getLibraryDisplayName(target)}）`,
          description: `原操作编号：${outcome.intent.operation}。刷新后仍可凭此编号查询接管状态。`,
        });
      }
    } catch (err) {
      const formatted = formatUserFacingError(err);
      setAcquireError(formatted);
      setPageError(formatted);
    } finally {
      setAcquireSubmitting(false);
    }
  }, [
    acquireReleaseUuid,
    acquireTarget,
    lookupResult,
    handoffByLibrary,
    pendingIntents,
    recordHandoffReceipt,
    resolveNamespace,
    submitManagedMutation,
  ]);

  const openStatusDrawer = useCallback(
    (record: LibrarySummary) => {
      lookupSeq.current++;
      lookupAbort.current?.abort();
      setLookupLoading(false);
      const last = handoffByLibrary[record.library_serial] ?? null;
      setStatusTarget(record);
      setLookupOperation(last?.operation ?? lastReleaseByLibrary[record.library_serial] ?? '');
      setLookupResult(last);
      setLookupError(null);
    },
    [handoffByLibrary, lastReleaseByLibrary],
  );

  const handleLookupHandoff = useCallback(async () => {
    if (!statusTarget) {
      return;
    }
    const op = lookupOperation.trim();
    if (!op) {
      setLookupError('请输入要查询的带库交还操作编号');
      return;
    }
    const seq = ++lookupSeq.current;
    lookupAbort.current?.abort();
    const controller = new AbortController();
    lookupAbort.current = controller;
    setLookupLoading(true);
    setLookupError(null);
    try {
      const namespace = await resolveNamespace(statusTarget);
      if (seq !== lookupSeq.current) return;
      const current = handoffByLibrary[statusTarget.library_serial];
      const isCurrent = current?.operation === op && current.namespace === namespace;
      const pending = pendingIntents.find((intent) =>
        intent.librarySerial === statusTarget.library_serial && intent.namespace === namespace &&
        intent.operation === op && intent.kind.startsWith('library-handoff-'),
      );
      let receipt: LibraryHandoff;
      if (pending) {
        const result = await checkIntentStatus(pending, controller.signal);
        if (result.state !== 'terminal' && result.state !== 'active')
          throw Error('无法确认当前接管回执，请刷新后重试');
        receipt = result.data as unknown as LibraryHandoff;
      } else {
        receipt = await getLibraryHandoff(statusTarget.library_serial, namespace, op, { signal: controller.signal });
      }
      if (seq !== lookupSeq.current) return;
      if (receipt.library_serial !== statusTarget.library_serial ||
          receipt.namespace !== namespace || receipt.operation !== op) throw Error('回执与查询目标不符');
      if (isCurrent) {
        setHandoffByLibrary((prev) => {
          const latest = prev[receipt.library_serial];
          return latest?.operation === op && latest.namespace === namespace
            ? { ...prev, [receipt.library_serial]: receipt } : prev;
        });
      }
      setLookupResult(receipt);
    } catch (err) {
      if (seq !== lookupSeq.current) return;
      setLookupResult(null);
      setLookupError(formatUserFacingError(err));
    } finally {
      if (seq === lookupSeq.current) setLookupLoading(false);
    }
  }, [checkIntentStatus, handoffByLibrary, lookupOperation, pendingIntents, resolveNamespace, statusTarget]);

  const handleOpenTapeFromDetail = useCallback(
    (barcode: string) => {
      if (!detailSerial) {
        return;
      }
      navigateWithScope(`/tapes?barcode=${encodeURIComponent(barcode)}`, {
        librarySerial: detailSerial,
      });
    },
    [detailSerial, navigateWithScope],
  );

  const openTopology = (record: LibrarySummary) => {
    if (record.registration_pending) {
      setReview({ library: record, details: true });
      return;
    }
    navigateWithScope('/libraries/' + encodeURIComponent(record.library_serial) + '/manage', {
      librarySerial: record.library_serial, logicalLibraryId: undefined, poolId: undefined,
    });
  };

  const renderCountCell = (record: LibrarySummary, count: number | undefined | null) => {
    const invState = resolveInventoryState(record);
    if (invState === 'uncollected' && (count === undefined || count === null)) {
      return <Typography.Text type="secondary">未采集</Typography.Text>;
    }
    if (typeof count === 'number') {
      return <MonoText>{count}</MonoText>;
    }
    return '—';
  };

  const columns: ColumnsType<LibrarySummary> = [
    {
      title: '名称或序列号',
      dataIndex: 'library_serial',
      key: 'name_or_serial',
      render: (serial: string, record: LibrarySummary) => {
        const displayName = getLibraryDisplayName(record);
        const hasAlias = displayName !== serial;
        return (
          <Space direction="vertical" size={0}>
            <Space size={6}>
              <Typography.Link
                strong
                onClick={(e) => {
                  e.stopPropagation();
                  openTopology(record);
                }}
              >
                {hasAlias ? displayName : <MonoText>{serial}</MonoText>}
              </Typography.Link>
              {selectedLibrary === serial && <Tag color="geekblue">当前</Tag>}
            </Space>
            {hasAlias && (
              <MonoText copyable>{serial}</MonoText>
            )}
          </Space>
        );
      },
    },
    {
      title: '厂商型号',
      key: 'vendor_model',
      render: (_, record) => formatVendorModel(record),
    },
    {
      title: '管理状态',
      key: 'management_status',
      render: (_, record) => {
        if (record.registration_pending) return <Tag color="blue">已登记 · 待接入</Tag>;
        const knownHandoff = handoffByLibrary[record.library_serial];
        if (knownHandoff) {
          const meta = handoffPhaseMeta(knownHandoff.phase);
          return <StatusPill tone={meta.tone}>{meta.label}</StatusPill>;
        }
        const invState = resolveInventoryState(record);
        if (invState === 'uncollected') {
          return <StatusPill tone="neutral">未采集</StatusPill>;
        }
        if (invState === 'stale') {
          return <StatusPill tone="warning">库存已过期</StatusPill>;
        }
        if (record.executor_ready === true) {
          return <StatusPill tone="ok">正常</StatusPill>;
        }
        if (record.executor_ready === false) {
          return <StatusPill tone="warning">暂不可用</StatusPill>;
        }
        return <StatusPill tone="neutral">状态未知</StatusPill>;
      },
    },
    {
      title: '逻辑库数',
      key: 'logical_library_count',
      render: (_, record) => {
        if (record.logical_partitioning_enabled === false) {
          return <Typography.Text type="secondary">未启用</Typography.Text>;
        }
        if (typeof record.logical_library_count === 'number') {
          return <MonoText>{record.logical_library_count}</MonoText>;
        }
        return '—';
      },
    },
    {
      title: '驱动器数',
      dataIndex: 'num_of_drives',
      key: 'num_of_drives',
      render: (count: number | undefined, record: LibrarySummary) =>
        renderCountCell(record, count),
    },
    {
      title: '存储槽数',
      dataIndex: 'num_of_slots',
      key: 'num_of_slots',
      render: (count: number | undefined, record: LibrarySummary) =>
        renderCountCell(record, count),
    },
    {
      title: '运维槽位数',
      key: 'shared_ie_slots',
      render: (_, record) => {
        const invState = resolveInventoryState(record);
        if (invState === 'uncollected') {
          return <Typography.Text type="secondary">未采集</Typography.Text>;
        }
        const count = record.shared_ie_slots?.length ?? record.num_of_ieslots;
        if (count == null) return '—';
        return (
          <Button
            type="link"
            size="small"
            aria-label={`查看 ${record.library_serial} 的运维槽位管理`}
            onClick={(event) => {
              event.stopPropagation();
              openTopology(record);
            }}
          >
            <MonoText>{count}</MonoText>
          </Button>
        );
      },
    },
    {
      title: '库存磁带数',
      dataIndex: 'num_of_volumes',
      key: 'num_of_volumes',
      render: (count: number | undefined, record: LibrarySummary) =>
        renderCountCell(record, count),
    },
    {
      title: '最近采集时间',
      key: 'collected_at',
      render: (_, record) => {
        const invState = resolveInventoryState(record);
        if (invState === 'uncollected') {
          return <Typography.Text type="secondary">未采集</Typography.Text>;
        }
        return formatDisplayTime(resolveInventoryCollectedAt(record));
      },
    },
    {
      title: '操作',
      key: 'actions',
      render: (_, record) => {
        const pending = record.registration_pending;
        const menuItems: MenuProps['items'] = [
          {
            type: 'group',
            label: '维护区',
            children: [
              {
                key: 'release',
                label: '整库交还 (Release)',
                icon: <ExportOutlined />,
                danger: true,
                disabled: isReadOnly || pending,
                onClick: () => {
                  setPageError(null);
                  setReleaseTarget(record);
                },
              },
              {
                key: 'acquire',
                label: '重新接管 (Acquire)',
                icon: <ImportOutlined />,
                disabled: isReadOnly || pending,
                onClick: () => openAcquireDrawer(record),
              },
              {
                key: 'handoff-status',
                label: '查询交还状态',
                disabled: pending,
                icon: <SearchOutlined />,
                onClick: () => openStatusDrawer(record),
              },
            ],
          },
          { type: 'divider' },
          {
            key: 'remove-management',
            label: '移除管理',
            icon: <DeleteOutlined />,
            danger: true,
            onClick: () => setReview({ library: record, details: false }),
          },
        ];

        return (
          <Space size={4} wrap onClick={(e) => e.stopPropagation()}>
            <Button
              size="small"
              type="link"
              icon={<EyeOutlined />}
              onClick={() => mockMode ? openTopology(record) : void loadDetail(record, 'basic')}
            >
              {mockMode ? '拓扑视图' : '详情'}
            </Button>
            <Button
              size="small"
              type="link"
              icon={<SyncOutlined />}
              disabled={isReadOnly || pending}
              loading={rescanLoadingSerial === record.library_serial}
              onClick={() => void handleRescan(record)}
            >
              重新盘点
            </Button>
            <Dropdown menu={{ items: menuItems }} trigger={['click']}>
              <Button size="small" type="link">
                更多 <DownOutlined />
              </Button>
            </Dropdown>
          </Space>
        );
      },
    },
  ];

  const activeDetailRecord = detailSerial
    ? libraries.find((item) => item.library_serial === detailSerial) ?? null
    : null;

  const mergedDetailLib = useMemo(() => {
    if (!activeDetailRecord && !detailData?.library) {
      return null;
    }
    return {
      ...(activeDetailRecord ?? {}),
      ...(detailData?.library ?? {}),
      library_serial:
        detailData?.library_serial ?? activeDetailRecord?.library_serial ?? '',
    };
  }, [activeDetailRecord, detailData]);

  const activeDetailHandoff = detailSerial
    ? detailData?.library.handoff ?? handoffByLibrary[detailSerial] ?? null
    : null;

  const detailDisplayName = mergedDetailLib
    ? getLibraryDisplayName(mergedDetailLib)
    : detailSerial ?? '';

  const detailInvState: InventoryState = mergedDetailLib
    ? resolveInventoryState(mergedDetailLib)
    : 'uncollected';
  const detailCollectedAt = mergedDetailLib
    ? resolveInventoryCollectedAt(mergedDetailLib)
    : null;
  const detailStorageSlots = useMemo(
    () => extractStorageSlots(mergedDetailLib),
    [mergedDetailLib],
  );
  const detailSharedIeSlots = useMemo(
    () => extractSharedIeSlots(mergedDetailLib),
    [mergedDetailLib],
  );
  const detailRobotMedia = useMemo(
    () => extractRobotMedia(mergedDetailLib),
    [mergedDetailLib],
  );
  const detailLayoutComplete = useMemo(
    () => isSlotLayoutComplete(mergedDetailLib, detailStorageSlots),
    [detailStorageSlots, mergedDetailLib],
  );

  // Fallback drives from drive_serials if listDrives returned empty
  const effectiveDetailDrives = useMemo<DriveItem[]>(() => {
    if (detailDrives.length > 0) {
      return detailDrives;
    }
    const serials = mergedDetailLib?.drive_serials;
    if (Array.isArray(serials) && serials.length > 0 && detailInvState !== 'uncollected') {
      return serials.map((serial) => ({
        serial,
        library_serial: detailSerial ?? undefined,
        mount_state: 'unknown',
      }));
    }
    return [];
  }, [detailDrives, detailInvState, detailSerial, mergedDetailLib]);

  return (
    <Space direction="vertical" size={16} style={{ width: '100%' }}>
      <PageHeaderBar
        title="物理带库"
        breadcrumbs={[{ title: '首页概览', path: '/overview' }, { title: '物理带库' }]}
        subtitle="管理物理带库的接入与移除，查看驱动器、库存和槽位分布"
        primaryAction={addLibraryButton}
        inventoryCollectedAt={headerInventoryMeta.collectedAt}
        inventoryState={headerInventoryMeta.state}
        pageRefreshedAt={pageRefreshedAt}
        refreshing={loading}
        onRefresh={() => void refreshAll()}
      />

      {pageError && (
        <Alert
          type="error"
          showIcon
          closable
          onClose={() => setPageError(null)}
          message="操作失败"
          description={pageError}
        />
      )}

      {pageNotice && (
        <Alert
          type={pageNotice.type}
          showIcon
          closable
          onClose={() => setPageNotice(null)}
          message={pageNotice.message}
          description={pageNotice.description}
        />
      )}

      <Card
        size="small"
        className="tv-table-card"
        style={{ borderColor: '#e0e7ef', borderRadius: 6 }}
        title="物理带库列表"
      >
        <Table<LibrarySummary>
          rowKey="library_serial"
          loading={loading}
          columns={columns}
          dataSource={scopedLibraries}
          pagination={false}
          size="middle"
          locale={{
            emptyText: ready && !loading ? (
              <Empty image={Empty.PRESENTED_IMAGE_SIMPLE} description="暂无已纳管的物理带库">
                {addLibraryButton}
              </Empty>
            ) : ready === false ? '暂时无法获取带库列表，请刷新重试' : '正在加载带库列表',
          }}
          onRow={(record) => ({
            onClick: () => openTopology(record),
            style: { cursor: 'pointer' },
          })}
        />
      </Card>

      {adding && (
        <AddLibraryDrawer
          managed={managed}
          ready={ready === true && !loading}
          readOnly={isReadOnly}
          onClose={() => setAdding(false)}
          onAdd={(library) => {
            void refreshAll();
            if (activeLibrary) selectLibrary(ALL_LIBRARIES);
            setAdding(false);
            setPageError(null);
            setPageNotice({
              type: 'success',
              message: `已添加 ${getLibraryDisplayName(library)}`,
              description: library.registration_pending ? '已登记设备，等待服务接入并核验驱动器。' : undefined,
            });
          }}
        />
      )}
      {review && (
        <LibraryReviewDrawer
          library={review.library}
          details={review.details}
          readOnly={isReadOnly}
          resolveNamespace={resolveNamespace}
          onClose={() => setReview(null)}
          onRemove={() => {
            if (selectedLibrary === review.library.library_serial) selectLibrary(ALL_LIBRARIES);
            void refreshAll();
            setReview(null);
            setPageError(null);
            setPageNotice({
              type: 'success',
              message: `已移除管理 ${getLibraryDisplayName(review.library)}`,
            });
          }}
        />
      )}

      {/* Detail Drawer with 6 Tabs */}
      <Drawer
        title={
          detailSerial ? (
            <Space>
              <span>物理带库详情</span>
              <Typography.Text strong>{detailDisplayName}</Typography.Text>
              {detailDisplayName !== detailSerial && <MonoText>{detailSerial}</MonoText>}
            </Space>
          ) : (
            '物理带库详情'
          )
        }
        width={860}
        open={detailSerial !== null}
        destroyOnClose
        onClose={() => {
          detailAbortRef.current?.abort();
          setDetailSerial(null);
        }}
        extra={
          activeDetailRecord ? (
            <Space size={8}>
              <Button
                size="small"
                icon={<ReloadOutlined />}
                loading={detailLoading}
                onClick={() => void loadDetail(activeDetailRecord)}
              >
                刷新
              </Button>
              <Button
                size="small"
                icon={<SyncOutlined />}
                disabled={isReadOnly}
                loading={rescanLoadingSerial === activeDetailRecord.library_serial}
                onClick={() => void handleRescan(activeDetailRecord)}
              >
                重新盘点
              </Button>
            </Space>
          ) : null
        }
      >
        {detailLoading ? (
          <div style={{ textAlign: 'center', padding: '48px 0' }}>
            <Spin />
          </div>
        ) : detailError ? (
          <Alert type="error" showIcon message="加载物理带库详情失败" description={detailError} />
        ) : mergedDetailLib ? (
          <Tabs
            activeKey={detailTab}
            onChange={(key) => setDetailTab(key)}
            items={[
              {
                key: 'basic',
                label: '基本信息',
                children: (
                  <Space direction="vertical" size={16} style={{ width: '100%' }}>
                    <Descriptions title="设备与库存信息" bordered size="small" column={2}>
                      <Descriptions.Item label="名称或序列号">
                        {detailDisplayName}
                      </Descriptions.Item>
                      <Descriptions.Item label="物理带库序列号">
                        <MonoText copyable>{mergedDetailLib.library_serial}</MonoText>
                      </Descriptions.Item>
                      <Descriptions.Item label="厂商 / 型号">
                        {formatVendorModel(mergedDetailLib)}
                      </Descriptions.Item>
                      <Descriptions.Item label="固件版本">
                        <MonoText>
                          {mergedDetailLib.firmware_version ??
                            mergedDetailLib.scsi_firmware_revision ??
                            '—'}
                        </MonoText>
                      </Descriptions.Item>
                      <Descriptions.Item label="最近采集时间">
                        {detailInvState === 'uncollected'
                          ? '未采集'
                          : formatDisplayTime(detailCollectedAt)}
                      </Descriptions.Item>
                      <Descriptions.Item label="逻辑划分">
                        {mergedDetailLib.logical_partitioning_enabled === true
                          ? `已启用（${detailLogicalLibraries.length || mergedDetailLib.logical_library_count || 0} 个逻辑带库）`
                          : mergedDetailLib.logical_partitioning_enabled === false
                            ? '未启用'
                            : detailLogicalLibraries.length > 0
                              ? `已启用（${detailLogicalLibraries.length} 个逻辑带库）`
                              : '未知'}
                      </Descriptions.Item>
                      <Descriptions.Item label="驱动器数">
                        {detailInvState === 'uncollected' &&
                        mergedDetailLib.num_of_drives === undefined
                          ? '未采集'
                          : mergedDetailLib.num_of_drives ?? effectiveDetailDrives.length}
                      </Descriptions.Item>
                      <Descriptions.Item label="存储槽数">
                        {detailInvState === 'uncollected' &&
                        mergedDetailLib.num_of_slots === undefined
                          ? '未采集'
                          : mergedDetailLib.num_of_slots ?? detailStorageSlots?.length ?? '—'}
                      </Descriptions.Item>
                      <Descriptions.Item label="运维槽位数">
                        {detailInvState === 'uncollected'
                          ? '未采集'
                          : detailSharedIeSlots !== null
                            ? detailSharedIeSlots.length
                            : mergedDetailLib.num_of_ieslots ?? '—'}
                      </Descriptions.Item>
                      <Descriptions.Item label="库存磁带数">
                        {detailInvState === 'uncollected' &&
                        mergedDetailLib.num_of_volumes === undefined
                          ? '未采集'
                          : mergedDetailLib.num_of_volumes ?? detailTapes.length}
                      </Descriptions.Item>
                    </Descriptions>

                    <div>
                      <Typography.Title level={5} style={{ marginTop: 0 }}>
                        整库交还与重新接管（维护区）
                      </Typography.Title>
                      <Alert
                        type="info"
                        showIcon
                        style={{ marginBottom: 12 }}
                        message="维护影响说明"
                        description="整库交还（Release）和重新接管（Acquire）影响整座物理带库；执行期间已有目录保留，驱动器内介质原位保留。重新接管须关联原交还回执编号。"
                      />

                      {activeDetailHandoff ? (
                        <Descriptions bordered size="small" column={1}>
                          <Descriptions.Item label="当前阶段">
                            <StatusPill tone={handoffPhaseMeta(activeDetailHandoff.phase).tone}>
                              {handoffPhaseMeta(activeDetailHandoff.phase).label}
                            </StatusPill>
                          </Descriptions.Item>
                          <Descriptions.Item label="操作编号">
                            <MonoText copyable>{activeDetailHandoff.operation}</MonoText>
                          </Descriptions.Item>
                          {activeDetailHandoff.release && (
                            <Descriptions.Item label="关联交还回执编号">
                              <MonoText copyable>{activeDetailHandoff.release}</MonoText>
                            </Descriptions.Item>
                          )}
                          <Descriptions.Item label="说明">
                            {activeDetailHandoff.detail || '—'}
                          </Descriptions.Item>
                        </Descriptions>
                      ) : (
                        <Alert
                          type="warning"
                          showIcon
                          message="交还状态未知"
                          description="当前无最新交还回执证据（不从库存存在推断整库交还状态）；可点击下方按钮发起交还或按操作编号查询交还回执。"
                        />
                      )}

                      {activeDetailRecord && (
                        <Space style={{ marginTop: 12 }} wrap>
                          <Button
                            danger
                            size="small"
                            icon={<ExportOutlined />}
                            disabled={isReadOnly}
                            onClick={() => setReleaseTarget(activeDetailRecord)}
                          >
                            整库交还 (Release)
                          </Button>
                          <Button
                            size="small"
                            icon={<ImportOutlined />}
                            disabled={isReadOnly}
                            onClick={() => openAcquireDrawer(activeDetailRecord)}
                          >
                            重新接管 (Acquire)
                          </Button>
                          <Button
                            size="small"
                            icon={<SearchOutlined />}
                            onClick={() => openStatusDrawer(activeDetailRecord)}
                          >
                            查询交还状态
                          </Button>
                        </Space>
                      )}
                    </div>
                  </Space>
                ),
              },
              {
                key: 'slots',
                label: '槽位视图',
                children: (
                  <LibrarySlotViewTab
                    librarySerial={mergedDetailLib.library_serial}
                    libraryDisplayName={detailDisplayName}
                    inventoryState={detailInvState}
                    drives={effectiveDetailDrives}
                    storageSlots={detailStorageSlots}
                    sharedIeSlots={detailSharedIeSlots}
                    robotMedia={detailRobotMedia}
                    layoutComplete={detailLayoutComplete}
                    logicalLibraries={detailLogicalLibraries}
                    onOpenTape={handleOpenTapeFromDetail}
                  />
                ),
              },
              {
                key: 'drives',
                label: `驱动器 (${effectiveDetailDrives.length})`,
                children: (
                  <Space direction="vertical" size={12} style={{ width: '100%' }}>
                    <div style={{ display: 'flex', justifyContent: 'flex-end' }}>
                      <Button
                        type="link"
                        size="small"
                        onClick={() =>
                          navigateWithScope('/drives', {
                            librarySerial: mergedDetailLib.library_serial,
                          })
                        }
                      >
                        在驱动器页面查看全部 <RightOutlined />
                      </Button>
                    </div>
                    <Table<DriveItem>
                      rowKey="serial"
                      size="small"
                      pagination={false}
                      dataSource={effectiveDetailDrives}
                      locale={{ emptyText: '暂无驱动器数据' }}
                      columns={[
                        {
                          title: '序列号',
                          dataIndex: 'serial',
                          key: 'serial',
                          render: (s: string) => <MonoText copyable>{s}</MonoText>,
                        },
                        {
                          title: '库内地址',
                          dataIndex: 'address',
                          key: 'address',
                          render: (addr?: number | null) =>
                            typeof addr === 'number' ? <MonoText>{addr}</MonoText> : '—',
                        },
                        {
                          title: '装载状态',
                          key: 'mount_state',
                          render: (_, drv) =>
                            drv.mount_state === 'loaded'
                              ? '已装带'
                              : drv.mount_state === 'empty'
                                ? '空闲'
                                : '未知',
                        },
                        {
                          title: '磁带条码',
                          key: 'barcode',
                          render: (_, drv) => {
                            const barcode =
                              drv.barcode ?? drv.loaded_barcode ?? drv.tape ?? drv.media ?? null;
                            if (!barcode) {
                              return '—';
                            }
                            return (
                              <Typography.Link onClick={() => handleOpenTapeFromDetail(barcode)}>
                                <MonoText>{barcode}</MonoText>
                              </Typography.Link>
                            );
                          },
                        },
                        {
                          title: '服务状态',
                          key: 'service_state',
                          render: (_, drv) => {
                            const key = drv.service_state ?? drv.state ?? '';
                            const meta = DRIVE_SERVICE_LABELS[key] ?? {
                              label: '未知',
                              tone: 'neutral' as StatusPillTone,
                            };
                            return <StatusPill tone={meta.tone}>{meta.label}</StatusPill>;
                          },
                        },
                      ]}
                    />
                  </Space>
                ),
              },
              {
                key: 'tapes',
                label: `磁带 (${detailTapes.length})`,
                children: (
                  <Space direction="vertical" size={12} style={{ width: '100%' }}>
                    <div style={{ display: 'flex', justifyContent: 'flex-end' }}>
                      <Button
                        type="link"
                        size="small"
                        onClick={() =>
                          navigateWithScope('/tapes', {
                            librarySerial: mergedDetailLib.library_serial,
                          })
                        }
                      >
                        在磁带页面查看全部 <RightOutlined />
                      </Button>
                    </div>
                    <Table<EnrichedTape>
                      rowKey="barcode"
                      size="small"
                      pagination={{ pageSize: 10, hideOnSinglePage: true }}
                      dataSource={detailTapes}
                      locale={{ emptyText: '暂无磁带记录' }}
                      columns={[
                        {
                          title: '条码',
                          dataIndex: 'barcode',
                          key: 'barcode',
                          render: (bc: string) => (
                            <Typography.Link onClick={() => handleOpenTapeFromDetail(bc)}>
                              <MonoText>{bc}</MonoText>
                            </Typography.Link>
                          ),
                        },
                        {
                          title: '存储池',
                          key: 'pool',
                          render: (_, tape) => resolveTapePoolName(tape) || '未分池',
                        },
                        {
                          title: '用途',
                          key: 'purpose',
                          render: (_, tape) =>
                            tape.purpose === 'cleaning' || tape.cleaning ? '清洗带' : '数据带',
                        },
                        {
                          title: '库存状态',
                          key: 'presence',
                          render: (_, tape) => formatTapePresence(tape.presence),
                        },
                        {
                          title: '当前位置',
                          key: 'location',
                          render: (_, tape) => formatTapeLocation(tape),
                        },
                        {
                          title: '剩余容量',
                          key: 'available',
                          render: (_, tape) =>
                            typeof tape.available === 'number'
                              ? formatCapacityBytes(tape.available, 'decimal')
                              : '—',
                        },
                      ]}
                    />
                  </Space>
                ),
              },
              {
                key: 'logical-libraries',
                label: `逻辑带库 (${detailLogicalLibraries.length})`,
                children: (
                  <Space direction="vertical" size={12} style={{ width: '100%' }}>
                    <div
                      style={{
                        display: 'flex',
                        justifyContent: 'space-between',
                        alignItems: 'center',
                      }}
                    >
                      <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                        逻辑带库仅划分驱动器和存储槽位；运维槽位由本物理带库内所有逻辑带库共用。
                      </Typography.Text>
                      <Button
                        type="link"
                        size="small"
                        onClick={() =>
                          navigateWithScope('/logical-libraries', {
                            librarySerial: mergedDetailLib.library_serial,
                          })
                        }
                      >
                        在逻辑带库页面查看全部 <RightOutlined />
                      </Button>
                    </div>
                    {detailLogicalLibraries.length === 0 ? (
                      <Empty
                        image={Empty.PRESENTED_IMAGE_SIMPLE}
                        description="当前物理带库暂无逻辑带库"
                      />
                    ) : (
                      <Table<LogicalLibraryRecord>
                        rowKey="id"
                        size="small"
                        pagination={false}
                        dataSource={detailLogicalLibraries}
                        columns={[
                          {
                            title: '逻辑带库名称',
                            dataIndex: 'name',
                            key: 'name',
                          },
                          {
                            title: '驱动器数',
                            key: 'drives',
                            render: (_, ll) => (
                              <MonoText>{ll.resources?.drives?.length ?? 0}</MonoText>
                            ),
                          },
                          {
                            title: '存储槽数',
                            key: 'storage_slots',
                            render: (_, ll) => (
                              <MonoText>{ll.resources?.storage_slots?.length ?? 0}</MonoText>
                            ),
                          },
                        ]}
                      />
                    )}
                  </Space>
                ),
              },
              {
                key: 'tasks',
                label: `相关任务 (${detailTasks.length})`,
                children: (
                  <Space direction="vertical" size={12} style={{ width: '100%' }}>
                    <div style={{ display: 'flex', justifyContent: 'flex-end' }}>
                      <Button
                        type="link"
                        size="small"
                        onClick={() =>
                          navigateWithScope('/tasks', {
                            librarySerial: mergedDetailLib.library_serial,
                          })
                        }
                      >
                        在任务中心查看全部 <RightOutlined />
                      </Button>
                    </div>
                    <Table<ManagementTask>
                      rowKey={(t) => `${t.epoch}-${t.operation}`}
                      size="small"
                      pagination={false}
                      dataSource={detailTasks}
                      locale={{ emptyText: '暂无相关任务' }}
                      columns={[
                        {
                          title: '任务类型',
                          key: 'kind',
                          render: (_, t) => {
                            const kind =
                              typeof t.request?.change?.kind === 'string'
                                ? t.request.change.kind
                                : '';
                            return TASK_KIND_LABELS[kind] ?? (kind || '管理任务');
                          },
                        },
                        {
                          title: '状态',
                          dataIndex: 'status',
                          key: 'status',
                          render: (status: ManagementTaskStatus) => {
                            const meta = TASK_STATUS_LABELS[status] ?? {
                              label: String(status),
                              tone: 'neutral' as StatusPillTone,
                            };
                            return <StatusPill tone={meta.tone}>{meta.label}</StatusPill>;
                          },
                        },
                        {
                          title: '提交时间',
                          dataIndex: 'created_at_millis',
                          key: 'created_at_millis',
                          render: (ms?: number) =>
                            typeof ms === 'number' && ms > 0
                              ? formatDisplayTime(new Date(ms).toISOString())
                              : '—',
                        },
                        {
                          title: '任务编号',
                          dataIndex: 'operation',
                          key: 'operation',
                          render: (op: string) => <MonoText copyable>{op}</MonoText>,
                        },
                      ]}
                    />
                  </Space>
                ),
              },
            ]}
          />
        ) : null}
      </Drawer>

      {/* High-risk Release Confirmation Modal */}
      <DestructiveConfirmModal
        open={releaseTarget !== null}
        title="确认执行整库交还（Release）"
        actionLabel="整库交还（Release）"
        librarySerial={releaseTarget?.library_serial ?? ''}
        targetLabel={releaseTarget ? getLibraryDisplayName(releaseTarget) : ''}
        requireTypedTarget={releaseTarget?.library_serial}
        impactSummary="整库交还将影响整座物理带库，期间将暂停该带库的驱动器与机械手调度。已有目录保留，驱动器内介质原位保留。请确认无进行中的业务读写后继续。"
        loading={releaseSubmitting}
        onConfirm={handleConfirmRelease}
        onCancel={() => {
          if (!releaseSubmitting) {
            setReleaseTarget(null);
          }
        }}
      />

      {/* Acquire Drawer */}
      <Drawer
        title={
          acquireTarget ? (
            <Space>
              <span>重新接管（Acquire）</span>
              <MonoText>{acquireTarget.library_serial}</MonoText>
            </Space>
          ) : (
            '重新接管（Acquire）'
          )
        }
        width={520}
        open={acquireTarget !== null}
        destroyOnClose
        onClose={() => {
          if (!acquireSubmitting) {
            setAcquireTarget(null);
          }
        }}
        extra={
          <Space>
            <Button disabled={acquireSubmitting} onClick={() => setAcquireTarget(null)}>
              取消
            </Button>
            <Button
              type="primary"
              loading={acquireSubmitting}
              onClick={() => void handleSubmitAcquire()}
            >
              提交接管
            </Button>
          </Space>
        }
      >
        <Space direction="vertical" size={16} style={{ width: '100%' }}>
          <Alert
            type="info"
            showIcon
            message="请确认外部应用已停用并释放物理带库"
            description="重新接管影响整座物理带库，已有目录保留，驱动器内介质原位保留。须提供原整库交还返回的回执编号。"
          />

          {acquireError && (
            <Alert type="error" showIcon message="重新接管失败" description={acquireError} />
          )}

          <Form layout="vertical">
            <Form.Item label="目标物理带库">
              <MonoText>{acquireTarget?.library_serial ?? '—'}</MonoText>
            </Form.Item>
            <Form.Item
              label="原交还回执编号"
              htmlFor="acquire-release-uuid"
              required
              extra="若当前会话已执行过整库交还，将自动带入该回执编号，也可手动输入。"
            >
              <Input
                id="acquire-release-uuid"
                value={acquireReleaseUuid}
                onChange={(e) => setAcquireReleaseUuid(e.target.value)}
                placeholder="例如：33333333-3333-4333-8333-333333333333"
                disabled={acquireSubmitting}
                autoComplete="off"
              />
            </Form.Item>
          </Form>
        </Space>
      </Drawer>

      {/* Handoff Status Lookup Drawer */}
      <Drawer
        title={
          statusTarget ? (
            <Space>
              <span>带库交还状态与回执</span>
              <MonoText>{statusTarget.library_serial}</MonoText>
            </Space>
          ) : (
            '带库交还状态与回执'
          )
        }
        width={580}
        open={statusTarget !== null}
        destroyOnClose
        onClose={() => { lookupSeq.current++; lookupAbort.current?.abort(); setLookupLoading(false); setStatusTarget(null); }}
      >
        <Space direction="vertical" size={16} style={{ width: '100%' }}>
          <Form layout="vertical">
            <Form.Item label="交还操作编号" htmlFor="handoff-lookup-operation">
              <Space.Compact style={{ width: '100%' }}>
                <Input
                  id="handoff-lookup-operation"
                  value={lookupOperation}
                  onChange={(e) => { lookupSeq.current++; lookupAbort.current?.abort(); setLookupLoading(false); setLookupResult(null); setLookupOperation(e.target.value); }}
                  placeholder="输入整库交还或重新接管的操作编号"
                  disabled={lookupLoading}
                  autoComplete="off"
                />
                <Button
                  type="primary"
                  icon={<SearchOutlined />}
                  loading={lookupLoading}
                  onClick={() => void handleLookupHandoff()}
                >
                  查询状态
                </Button>
              </Space.Compact>
            </Form.Item>
          </Form>

          {lookupError && (
            <Alert type="error" showIcon message="查询交还状态失败" description={lookupError} />
          )}

          {lookupResult && (
            <>
              <Divider style={{ margin: '4px 0' }} />
              <Descriptions title="交还回执详情" bordered size="small" column={1}>
                <Descriptions.Item label="物理带库">
                  <MonoText>{lookupResult.library_serial}</MonoText>
                </Descriptions.Item>
                <Descriptions.Item label="当前阶段">
                  <StatusPill tone={handoffPhaseMeta(lookupResult.phase).tone}>
                    {handoffPhaseMeta(lookupResult.phase).label}
                  </StatusPill>
                </Descriptions.Item>
                <Descriptions.Item label="操作编号（回执）">
                  <MonoText copyable>{lookupResult.operation}</MonoText>
                </Descriptions.Item>
                <Descriptions.Item label="关联交还回执编号">
                  {lookupResult.release ? <MonoText copyable>{lookupResult.release}</MonoText> : '—'}
                </Descriptions.Item>
                <Descriptions.Item label="涉及设备">
                  {lookupResult.devices && lookupResult.devices.length > 0 ? (
                    <Space wrap size={4}>
                      {lookupResult.devices.map((dev) => (
                        <Tag key={dev}>
                          <MonoText>{dev}</MonoText>
                        </Tag>
                      ))}
                    </Space>
                  ) : (
                    '—'
                  )}
                </Descriptions.Item>
                <Descriptions.Item label="状态说明">
                  {lookupResult.detail || '—'}
                </Descriptions.Item>
              </Descriptions>

              {!isReadOnly && statusTarget && lookupResult.library_serial === statusTarget.library_serial &&
                (lookupResult.phase === 'blocked' && lookupResult.release ||
                  lookupResult.phase === 'released' &&
                  handoffByLibrary[statusTarget.library_serial]?.operation === lookupResult.operation) && (
                <Button
                  type="primary"
                  icon={<ImportOutlined />}
                  onClick={() => {
                    const target = statusTarget;
                    setStatusTarget(null);
                    setAcquireTarget(target);
                    setAcquireReleaseUuid(lookupResult.release ?? lookupResult.operation);
                    setAcquireError(null);
                  }}
                >
                  {lookupResult.phase === 'blocked' ? '继续原接管操作' : '使用此回执发起重新接管 (Acquire)'}
                </Button>
              )}
            </>
          )}
        </Space>
      </Drawer>
    </Space>
  );
};

export default LibrariesPage;
