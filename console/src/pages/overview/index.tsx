import { isReadOnlyConsole } from '@/services/http';
import {mockMode} from '@/services/mockMode';
import {useDrafts} from '../media-groups/drafts';
import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { Alert, Button, Card, Empty, Progress, Space, Spin, Table, Tooltip, Typography } from 'antd';
import type { ColumnsType } from 'antd/es/table';
import {
  AppstoreOutlined,
  CheckCircleOutlined,
  ClockCircleOutlined,
  CloseCircleOutlined,
  DatabaseOutlined,
  HddOutlined,
  InboxOutlined,
  PlayCircleOutlined,
  FolderOpenOutlined,
  InfoCircleOutlined,
  RightOutlined,
  StopOutlined,
  SyncOutlined,
} from '@ant-design/icons';
import { MonoText } from '@/components/MonoText';
import { PageHeaderBar, formatDisplayTime } from '@/components/PageHeaderBar';
import { StatusPill } from '@/components/StatusPill';
import type { StatusPillTone } from '@/components/StatusPill';
import { ALL_LIBRARIES, useLibraryContext } from '@/context/LibraryContext';
import { listDrives } from '@/services/drivesApi';
import type { DriveItem } from '@/services/drivesApi';
import { formatUserFacingError } from '@/services/http';
import { getLibraryDetail, getLibraryDisplayName, resolveInventoryState } from '@/services/librariesApi';
import type { LibraryDetailView } from '@/services/librariesApi';
import { listLogicalLibraries } from '@/services/logicalLibrariesApi';
import type { LogicalLibraryRecord } from '@/services/logicalLibrariesApi';
import { listLibraryPools } from '@/services/poolsApi';
import type { PoolRecord } from '@/services/poolsApi';
import { formatCapacityBytes, listLibraryTapes } from '@/services/tapesApi';
import type { EnrichedTape } from '@/services/tapesApi';
import {
  extractTaskStageText,
  extractTaskTarget,
  getTaskKind,
  getTaskKindLabel,
  isWaitingForSharedIe,
  listTasks,
} from '@/services/tasksApi';
import type { ManagementTask, ManagementTaskStatus } from '@/services/tasksApi';
import type { LibrarySummary } from '@/services/types';
import styles from './index.less';
import { computeOverviewAggregate } from './overviewStats';
import type { PerLibraryOverviewData } from './overviewStats';

const TASK_STATUS_META: Record<
  ManagementTaskStatus,
  { label: string; tone: StatusPillTone; icon: React.ReactNode }
> = {
  queued: { label: '排队中', tone: 'neutral', icon: <ClockCircleOutlined /> },
  running: { label: '执行中', tone: 'warning', icon: <SyncOutlined spin /> },
  succeeded: { label: '成功', tone: 'ok', icon: <CheckCircleOutlined /> },
  failed: { label: '失败', tone: 'error', icon: <CloseCircleOutlined /> },
  cancelled: { label: '已取消', tone: 'neutral', icon: <StopOutlined /> },
};

function isAbortError(err: unknown): boolean {
  if (err instanceof Error && err.name === 'AbortError') {
    return true;
  }
  return typeof err === 'object' && err !== null && (err as { name?: unknown }).name === 'AbortError';
}

const MAX_OVERVIEW_PAGES = 10;
const OVERVIEW_PAGE_SIZE = 100;

async function fetchAllTapesForLibrary(
  serial: string,
  namespace: string,
  signal: AbortSignal,
): Promise<{ items: EnrichedTape[]; truncated: boolean }> {
  const items: EnrichedTape[] = [];
  let after: string | undefined;
  let pages = 0;

  while (pages < MAX_OVERVIEW_PAGES) {
    const res = await listLibraryTapes(serial, namespace, {
      limit: 100,
      after,
      signal,
    });
    if (Array.isArray(res.items)) {
      items.push(...res.items);
    }
    pages += 1;
    if (!res.next) {
      return { items, truncated: false };
    }
    after = res.next;
  }

  return { items, truncated: true };
}

async function fetchOverviewTasks(serial: string, namespace: string, signal: AbortSignal) {
  const tasks = new Map<string, ManagementTask>();
  const cursors = new Set<string>();
  let after: string | undefined;
  for (let page = 0; page < MAX_OVERVIEW_PAGES; page++) {
    const result = await listTasks(serial, namespace, after, OVERVIEW_PAGE_SIZE, signal);
    if (result.library_serial !== serial || result.namespace !== namespace)
      throw Error('任务列表与带库范围不匹配');
    for (const task of result.items) tasks.set(`${task.epoch}/${task.operation}`, task);
    after = result.next || undefined;
    if (!after || cursors.has(after)) break;
    cursors.add(after);
  }
  return { items: [...tasks.values()], next: after };
}

const OverviewPage: React.FC = () => {
  const {
    libraries,
    selectedLibrary,
    activeLibrary,
    contextsByLibrary,
    loading: ctxLoading,
    error: ctxError,
    pageRefreshedAt,
    openSharedIeDrawer,
    getContextForLibrary,
    refreshAll,
    navigateWithScope,
  } = useLibraryContext();

  const [loadedBySerial, setLoadedBySerial] = useState<Record<string, PerLibraryOverviewData>>({});
  const [failedSerials, setFailedSerials] = useState<string[]>([]);
  const [failedDetails, setFailedDetails] = useState<Record<string, string>>({});
  const [dataLoading, setDataLoading] = useState<boolean>(false);
  const [localRefreshedAt, setLocalRefreshedAt] = useState<string | null>(null);

  const reqSeqRef = useRef<number>(0);
  const abortRef = useRef<AbortController | null>(null);

  const scopedLibraries = useMemo<LibrarySummary[]>(
    () => (activeLibrary ? [activeLibrary] : libraries),
    [activeLibrary, libraries],
  );

  const loadOverviewData = useCallback(
    async (targets: LibrarySummary[]) => {
      abortRef.current?.abort();
      const controller = new AbortController();
      abortRef.current = controller;
      const seq = reqSeqRef.current + 1;
      reqSeqRef.current = seq;

      if (targets.length === 0) {
        setLoadedBySerial({});
        setFailedSerials([]);
        setFailedDetails({});
        setDataLoading(false);
        return;
      }

      setDataLoading(true);
      const nextLoaded: Record<string, PerLibraryOverviewData> = {};
      const nextFailed: string[] = [];
      const nextFailedDetails: Record<string, string> = {};

      await Promise.all(
        targets.map(async (lib) => {
          const serial = lib.library_serial;
          try {
            let namespace: string | null = lib.namespace ?? contextsByLibrary[serial]?.namespace ?? null;
            if (!namespace) {
              const ctx = await getContextForLibrary(serial);
              if (reqSeqRef.current !== seq) {
                return;
              }
              namespace = ctx?.namespace ?? null;
            }
            if (!namespace) {
              throw new Error('无法获取物理带库目录上下文');
            }

            const poolNamespace = namespace;
            const logicalList = listLogicalLibraries(serial, namespace, controller.signal);
            const initialInvState = resolveInventoryState(lib);

            const [detailRes, logicalRes, drivesRes, tapesRes, poolsRes, tasksRes] =
              await Promise.allSettled([
                getLibraryDetail(serial, namespace, controller.signal),
                logicalList,
                initialInvState === 'uncollected'
                  ? Promise.resolve(null)
                  : listDrives(serial, namespace, undefined, controller.signal),
                initialInvState === 'uncollected'
                  ? Promise.resolve(null)
                  : fetchAllTapesForLibrary(serial, namespace, controller.signal),
                logicalList.then((logical) =>
                  listLibraryPools(serial, poolNamespace, logical, controller.signal, MAX_OVERVIEW_PAGES),
                ),
                fetchOverviewTasks(serial, namespace, controller.signal),
              ]);

            if (reqSeqRef.current !== seq) {
              return;
            }

            // If all primary queries failed for this library, mark the library as failed (AC12)
            const detailOk = detailRes.status === 'fulfilled';
            const drivesOk = drivesRes.status === 'fulfilled';
            const tapesOk = tapesRes.status === 'fulfilled';
            const poolsOk = poolsRes.status === 'fulfilled';
            const tasksOk = tasksRes.status === 'fulfilled';

            if (!detailOk && !drivesOk && !tapesOk && !poolsOk && !tasksOk) {
              const firstErr =
                detailRes.status === 'rejected' ? detailRes.reason : new Error('加载失败');
              if (isAbortError(firstErr)) {
                return;
              }
              nextFailed.push(serial);
              nextFailedDetails[serial] = formatUserFacingError(firstErr);
              return;
            }

            const detail: LibraryDetailView | null = detailOk ? detailRes.value.library : null;
            const logicalLibraries: LogicalLibraryRecord[] =
              logicalRes.status === 'fulfilled' && Array.isArray(logicalRes.value.items)
                ? logicalRes.value.items
                : [];
            const logicalLibrariesKnown = logicalRes.status === 'fulfilled';

            const drives: DriveItem[] =
              drivesOk && drivesRes.value && Array.isArray(drivesRes.value.items)
                ? drivesRes.value.items
                : [];
            const drivesKnown = drivesOk && drivesRes.value !== null;

            const tapes: EnrichedTape[] = tapesOk && tapesRes.value ? tapesRes.value.items : [];
            const tapesKnown = tapesOk && tapesRes.value !== null;
            const tapesTruncated = Boolean(tapesOk && tapesRes.value?.truncated);

            const pools: PoolRecord[] = poolsOk ? poolsRes.value.items : [];
            const poolsKnown = poolsOk;
            const poolsTruncated = Boolean(poolsOk && poolsRes.value.truncated);

            const tasks: ManagementTask[] =
              tasksOk && Array.isArray(tasksRes.value.items) ? tasksRes.value.items : [];
            const tasksKnown = tasksOk;

            nextLoaded[serial] = {
              library: lib,
              detail,
              logicalLibraries,
              logicalLibrariesKnown,
              drives,
              drivesKnown,
              tapes,
              tapesKnown,
              tapesTruncated,
              pools,
              poolsKnown,
              poolsTruncated,
              tasks,
              tasksKnown,
              tasksTruncated: tasksOk && Boolean(tasksRes.value.next),
            };
          } catch (err) {
            if (reqSeqRef.current !== seq || isAbortError(err)) {
              return;
            }
            nextFailed.push(serial);
            nextFailedDetails[serial] = formatUserFacingError(err);
          }
        }),
      );

      if (reqSeqRef.current !== seq) {
        return;
      }

      setLoadedBySerial(nextLoaded);
      setFailedSerials(nextFailed);
      setFailedDetails(nextFailedDetails);
      setLocalRefreshedAt(new Date().toISOString());
      setDataLoading(false);
    },
    [contextsByLibrary, getContextForLibrary],
  );

  useEffect(() => {
    void loadOverviewData(scopedLibraries);
    return () => {
      abortRef.current?.abort();
    };
  }, [loadOverviewData, scopedLibraries]);

  const stats = useMemo(
    () => computeOverviewAggregate(scopedLibraries, loadedBySerial, failedSerials),
    [failedSerials, loadedBySerial, scopedLibraries],
  );

  const scopeValue = selectedLibrary ?? ALL_LIBRARIES;
  const topologyPath = scopeValue ? `/libraries/${encodeURIComponent(scopeValue)}/manage` : '/libraries';
  const activeScopeForNav = useMemo(() => ({ librarySerial: scopeValue }), [scopeValue]);

  const isBusy = ctxLoading || dataLoading;
  const hasPartialFailure = stats.failedPhysicalLibraries > 0 && stats.loadedPhysicalLibraries > 0;
  const hasAllFailure =
    stats.totalPhysicalLibraries > 0 && stats.failedPhysicalLibraries === stats.totalPhysicalLibraries;

  const libraryNameMap = useMemo(() => {
    const map: Record<string, string> = {};
    for (const lib of libraries) {
      map[lib.library_serial] = getLibraryDisplayName(lib);
    }
    return map;
  }, [libraries]);

  const recentTaskColumns: ColumnsType<ManagementTask> = [
    {
      title: '任务类型',
      key: 'kind',
      render: (_, task) => getTaskKindLabel(getTaskKind(task)),
    },
    {
      title: '操作对象',
      key: 'target',
      render: (_, task) => <MonoText>{extractTaskTarget(task)}</MonoText>,
    },
    {
      title: '物理带库',
      dataIndex: 'library_serial',
      key: 'library_serial',
      render: (serial: string) => libraryNameMap[serial] ?? serial,
    },
    {
      title: '状态',
      dataIndex: 'status',
      key: 'status',
      render: (status: ManagementTaskStatus) => {
        const meta = TASK_STATUS_META[status] ?? {
          label: String(status),
          tone: 'neutral' as StatusPillTone,
          icon: null,
        };
        return (
          <StatusPill tone={meta.tone}>
            {meta.icon}
            <span>{meta.label}</span>
          </StatusPill>
        );
      },
    },
    {
      title: '当前阶段',
      key: 'stage',
      render: (_, task) => {
        const stage = extractTaskStageText(task);
        return task.status === 'running' && isWaitingForSharedIe(task) ? (
          <Button type="link" size="small" onClick={() => openSharedIeDrawer(task.library_serial)}>
            等待运维槽位空位 <RightOutlined />
          </Button>
        ) : stage === TASK_STATUS_META[task.status]?.label ? (
          '—'
        ) : (
          stage
        );
      },
    },
    {
      title: '提交时间',
      dataIndex: 'created_at_millis',
      key: 'created_at_millis',
      render: (millis?: number) =>
        typeof millis === 'number' && millis > 0
          ? formatDisplayTime(new Date(millis).toISOString())
          : '—',
    },
    {
      title: '任务编号',
      dataIndex: 'operation',
      key: 'operation',
      render: (op: string) => (
        <Typography.Text className="tv-mono" title={op} copyable={{ text: op }}>
          {op.length > 12 ? '…' + op.slice(-8) : op}
        </Typography.Text>
      ),
    },
  ];

  const { capacity, tapeAllocation, driveMount } = stats;
  const invValue = (n: number | null) => (stats.allUncollected ? '未采集' : n);
  const { d: plans } = useDrafts();
  const metrics = [
    {
      key: 'libraries',
      label: '物理带库',
      icon: <DatabaseOutlined />,
      iconClass: styles.iconLibraries,
      value: ctxError && !libraries.length ? null : stats.totalPhysicalLibraries,
    },
    {
      key: 'logical-libraries',
      label: '逻辑带库',
      icon: <AppstoreOutlined />,
      iconClass: styles.iconLogical,
      value: stats.logicalLibraryCount,
    },
    {
      key: 'drives',
      label: '驱动器',
      icon: <HddOutlined />,
      iconClass: styles.iconDrives,
      value: invValue(stats.driveCount),
    },
    {
      key: 'tapes',
      label: '库存磁带',
      icon: <InboxOutlined />,
      iconClass: styles.iconTapes,
      value: invValue(stats.inventoryTapeCount),
      query: '?presence=observed',
    },
    {
      key: 'storage-pools',
      label: '存储池',
      icon: <FolderOpenOutlined />,
      iconClass: styles.iconPools,
      value: isReadOnlyConsole() ? stats.ordinaryPoolCount : plans.pools.length,
    },
    {
      key: 'tasks',
      label: '执行中任务',
      icon: <PlayCircleOutlined />,
      iconClass: styles.iconTasks,
      value: stats.runningTaskCount,
      query: '?status=running',
    },
  ];
  const allocation = [
    { label: '已分池', count: tapeAllocation.pooledData, color: '#2563eb' },
    { label: '未分池', count: tapeAllocation.unpooledData, color: '#0d9488' },
    { label: '归属未知', count: tapeAllocation.unknownOwnershipData, color: '#94a3b8' },
    { label: '清洗带', count: tapeAllocation.cleaningObserved, color: '#d97706' },
  ];
  const driveStatusSegments = [
    { label: '已装带', count: driveMount.loaded, color: '#2563eb' },
    { label: '未装带', count: driveMount.empty, color: '#10b981' },
    { label: '未知', count: driveMount.unknown, color: '#94a3b8' },
  ];
  const slots = [
    { key: 'storage', label: '存储槽', ...stats.storageSlots },
    { key: 'shared-ie', label: '运维槽位', ...stats.sharedIeSlots },
  ];
  const noInventory = stats.allUncollected ? '未采集' : '暂无库存信息';
  const showBytes = (n: number) => (capacity.validTapeCount ? formatCapacityBytes(n, 'decimal') : '—');

  return (
    <div className={styles.overview}>
      <PageHeaderBar
        title="首页概览"
        extra={!isReadOnlyConsole() && <Space><Button onClick={()=>navigateWithScope('/media-groups')}>{mockMode?'介质组':'介质组草稿'} {plans.groups.length}</Button></Space>}
        inventoryCollectedAt={stats.latestInventoryCollectedAt}
        inventoryState={stats.aggregateInventoryState}
        pageRefreshedAt={localRefreshedAt ?? pageRefreshedAt}
        refreshing={isBusy}
        onRefresh={() => void refreshAll()}
      />

      {ctxError && (
        <Alert
          type="error"
          showIcon
          message="加载物理带库列表失败"
          description={ctxError}
          action={
            <Button size="small" onClick={() => void refreshAll()}>
              重新加载
            </Button>
          }
        />
      )}

      {hasPartialFailure && (
        <Alert
          type="warning"
          showIcon
          message={`已获取 ${stats.loadedPhysicalLibraries}/${stats.totalPhysicalLibraries} 座带库，统计仅含已加载的带库`}
          description={Object.entries(failedDetails)
            .map(([serial, msg]) => `${libraryNameMap[serial] ?? serial}：${msg}`)
            .join('；')}
          action={
            <Button size="small" onClick={() => void loadOverviewData(scopedLibraries)}>
              重新加载
            </Button>
          }
        />
      )}

      {hasAllFailure && (
        <Alert
          type="error"
          showIcon
          message="物理带库统计数据加载失败"
          description={Object.values(failedDetails)[0] ?? '暂时无法获取物理带库数据，请稍后重试'}
          action={
            <Button size="small" onClick={() => void loadOverviewData(scopedLibraries)}>
              重新加载
            </Button>
          }
        />
      )}

      {stats.uncollectedLibraries > 0 && stats.collectedLibraries > 0 && (
        <Alert
          type="info"
          showIcon
          message={`部分物理带库尚未采集库存（已采集 ${stats.collectedLibraries}/${stats.loadedPhysicalLibraries} 座）`}
          description="未采集的物理带库不计作空库（0），请在「物理带库」页执行重新盘点以获取库存。"
        />
      )}

      {stats.hasTruncatedData && (
        <Alert
          type="info"
          showIcon
          message="部分统计仅包含已加载的记录"
          description={`每座带库最多统计 1000 盘磁带、1000 个普通池和 ${MAX_OVERVIEW_PAGES * OVERVIEW_PAGE_SIZE} 条任务，请前往对应列表查看完整记录。`}
        />
      )}

      {stats.incompleteSections.length > 0 && (
        <Alert
          type="info"
          showIcon
          message={stats.incompleteSections.join('、') + '数据不完整，仅统计已获取的记录'}
        />
      )}

      <Spin spinning={isBusy && stats.loadedPhysicalLibraries === 0}>
        <div className={styles.metrics}>
          {metrics.map(({ key, label, icon, iconClass, value, query }) => (
            <button
              type="button"
              key={key}
              data-testid={`metric-card-${key}`}
              className={styles.metric}
              onClick={() => navigateWithScope(['logical-libraries', 'drives', 'ie-slots'].includes(key) ? topologyPath : '/' + key + (query ?? ''), activeScopeForNav)}
            >
              <span className={`${styles.icon} ${iconClass}`}>{icon}</span>
              <span>{label}</span>
              <strong>{value ?? '—'}</strong>
            </button>
          ))}
        </div>

        <div className={styles.panels}>
          <Card
            size="small"
            data-testid="overview-card-capacity"
            title={
              <Space size={6}>
                数据带容量
                <Tooltip title="仅统计已采集容量的在库数据带。每盘磁带只计算一次。">
                  <InfoCircleOutlined tabIndex={0} aria-label="容量统计说明" style={{ color: '#64748b' }} />
                </Tooltip>
              </Space>
            }
            extra={
              stats.tapeDetailsKnown &&
              capacity.totalObservedDataTapes > 0 && (
                <span className={styles.note}>
                  已采集 {capacity.validTapeCount}/{capacity.totalObservedDataTapes} 盘
                </span>
              )
            }
          >
            {!stats.tapeDetailsKnown ? (
              <span className={styles.emptyNote}>{noInventory}</span>
            ) : capacity.totalObservedDataTapes === 0 ? (
              <span className={styles.emptyNote}>暂无在库数据带</span>
            ) : (
              <div className={styles.capacity}>
                <div className={styles.capacityRing}>
                  <Progress
                    aria-label="已采集数据带的容量使用率"
                    type="circle"
                    size={96}
                    strokeWidth={9}
                    trailColor="#e2e8f0"
                    strokeColor={{ '0%': '#2563eb', '100%': '#0ea5e9' }}
                    percent={capacity.utilizationPercent ?? 0}
                    format={() =>
                      capacity.utilizationPercent === null
                        ? '—'
                        : capacity.utilizationPercent.toFixed(1) + '%'
                    }
                  />
                </div>
                <dl className={styles.values}>
                  <div>
                    <dt>总容量</dt>
                    <dd>{showBytes(capacity.totalUsableBytes)}</dd>
                  </div>
                  <div>
                    <dt>已用</dt>
                    <dd>{showBytes(capacity.totalUsedBytes)}</dd>
                  </div>
                  <div>
                    <dt>剩余</dt>
                    <dd>{showBytes(capacity.totalUsableBytes - capacity.totalUsedBytes)}</dd>
                  </div>
                </dl>
              </div>
            )}
          </Card>

          <Card title="磁带分配" size="small" data-testid="overview-card-allocation">
            {!stats.tapeDetailsKnown ? (
              <span className={styles.emptyNote}>{noInventory}</span>
            ) : (
              <>
                <dl className={styles.values}>
                  {allocation.map(({ label, count, color }) => (
                    <div key={label}>
                      <dt>
                        <i style={{ background: color }} />
                        {label}
                      </dt>
                      <dd>{count}</dd>
                    </div>
                  ))}
                </dl>
                <div className={styles.bar} aria-hidden="true">
                  {allocation.map(({ label, count, color }) =>
                    count > 0 ? <span key={label} style={{ flex: count, background: color }} /> : null,
                  )}
                </div>
                {tapeAllocation.notObservedPooled > 0 && (
                  <button
                    type="button"
                    className={styles.missing}
                    onClick={() => navigateWithScope('/tapes?presence=not_observed', activeScopeForNav)}
                  >
                    另有 {tapeAllocation.notObservedPooled} 盘已分池磁带本次未发现 <RightOutlined />
                  </button>
                )}
              </>
            )}
          </Card>

          <Card title="驱动器装载" size="small" data-testid="overview-card-drives">
            {stats.driveCount === null ? (
              <span className={styles.emptyNote}>{noInventory}</span>
            ) : (
              <>
                <dl className={styles.values}>
                  {driveStatusSegments.map(({ label, count, color }) => (
                    <div key={label}>
                      <dt>
                        <i style={{ background: color }} />
                        {label}
                      </dt>
                      <dd>{count}</dd>
                    </div>
                  ))}
                </dl>
                <div className={styles.bar} aria-hidden="true">
                  {driveStatusSegments.map(({ label, count, color }) =>
                    count > 0 ? <span key={label} style={{ flex: count, background: color }} /> : null,
                  )}
                </div>
              </>
            )}
          </Card>

          <Card
            title="槽位占用"
            size="small"
            data-testid="overview-card-slots"
            extra={
              <Button type="link" size="small" onClick={() => navigateWithScope(topologyPath, activeScopeForNav)}>
                运维槽位管理 <RightOutlined />
              </Button>
            }
          >
            <div className={styles.slotList}>
              {slots.map(({ key, label, occupied, total, collected }) => (
                <div className={styles.slot} key={key}>
                  <span className={styles.slotLabel}>{label}</span>
                  {occupied !== null && total !== null && total > 0 ? (
                    <div className={styles.bar} aria-hidden="true">
                      <span
                        style={{
                          width: (100 * occupied) / total + '%',
                          background: occupied === total ? '#d97706' : '#2563eb',
                        }}
                      />
                    </div>
                  ) : (
                    <span />
                  )}
                  <span className={styles.slotSummary} data-testid={key + '-slot-summary'}>
                    {!collected || total === null
                      ? '—'
                      : occupied === null
                        ? `共 ${total}（占用未知）`
                        : `已占用 ${occupied} / 共 ${total}${key === 'shared-ie' ? ' · 空闲 ' + (total - occupied) : ''}`}
                  </span>
                </div>
              ))}
              {!stats.sharedIeSlots.collected && (
                <span className={styles.note}>暂无运维槽位库存信息</span>
              )}
            </div>
          </Card>
        </div>
        {/* Bottom: Recent Tasks */}
        <Card
          title={Object.values(loadedBySerial).some((entry) => entry.tasksTruncated) ? "已加载任务（部分数据）" : "最近任务"}
          size="small"
          className={styles.tasksCard}
          extra={
            <Button
              type="link"
              size="small"
              onClick={() => navigateWithScope('/tasks', activeScopeForNav)}
            >
              查看全部 <RightOutlined />
            </Button>
          }
        >
          {stats.recentTasks.length === 0 ? (
            <Empty
              image={Empty.PRESENTED_IMAGE_SIMPLE}
              description={stats.runningTaskCount === null ? '暂无任务数据' : '暂无最近管理任务'}
            />
          ) : (
            <Table<ManagementTask>
              rowKey={(task) => `${task.library_serial}-${task.epoch}-${task.operation}`}
              scroll={{ x: 840 }}
              columns={recentTaskColumns}
              dataSource={stats.recentTasks}
              pagination={false}
              size="small"
            />
          )}
        </Card>
      </Spin>
    </div>
  );
};

export default OverviewPage;
