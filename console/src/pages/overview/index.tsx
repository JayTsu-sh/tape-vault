import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  Alert,
  Button,
  Card,
  Col,
  Divider,
  Empty,
  Progress,
  Row,
  Select,
  Space,
  Spin,
  Statistic,
  Table,
  Tag,
  Typography,
} from 'antd';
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
import {
  getLibraryDetail,
  getLibraryDisplayName,
  resolveInventoryState,
} from '@/services/librariesApi';
import type { LibraryDetailView } from '@/services/librariesApi';
import { listLogicalLibraries } from '@/services/logicalLibrariesApi';
import type { LogicalLibraryRecord } from '@/services/logicalLibrariesApi';
import { listPools } from '@/services/poolsApi';
import type { PoolRecord } from '@/services/poolsApi';
import { formatCapacityBytes, listLibraryTapes } from '@/services/tapesApi';
import type { EnrichedTape } from '@/services/tapesApi';
import { listTasks } from '@/services/tasksApi';
import type { ManagementTask, ManagementTaskStatus } from '@/services/tasksApi';
import type { LibrarySummary } from '@/services/types';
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

const TASK_KIND_LABELS: Record<string, string> = {
  'library-rescan': '物理带库重新盘点',
  'media-move': '磁带位置移动',
  'media-assign': '磁带初始化并分配',
  'media-import': '导入已有数据',
  'media-unassign': '取消磁带分配',
  'media-validate': '磁带校验',
  'media-online': '磁带上线',
  'media-reclaim': '磁带空间回收',
  tape: '更新磁带状态',
  pool: '更新磁带池',
  'pool-delete': '删除磁带池',
};

function formatTaskKind(task: ManagementTask): string {
  const kind = typeof task.request?.change?.kind === 'string' ? task.request.change.kind : '';
  return TASK_KIND_LABELS[kind] ?? (kind || '管理任务');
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

const MAX_OVERVIEW_PAGES = 10;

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

async function fetchAllPoolsForLibrary(
  serial: string,
  namespace: string,
  signal: AbortSignal,
): Promise<{ items: PoolRecord[]; truncated: boolean }> {
  const items: PoolRecord[] = [];
  let after: string | undefined;
  let pages = 0;

  while (pages < MAX_OVERVIEW_PAGES) {
    const res = await listPools(serial, namespace, {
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

const OverviewPage: React.FC = () => {
  const {
    libraries,
    selectedLibrary,
    activeLibrary,
    contextsByLibrary,
    loading: ctxLoading,
    error: ctxError,
    pageRefreshedAt,
    selectLibrary,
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
            let namespace: string | null =
              lib.namespace ?? contextsByLibrary[serial]?.namespace ?? null;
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

            const initialInvState = resolveInventoryState(lib);

            const [detailRes, logicalRes, drivesRes, tapesRes, poolsRes, tasksRes] =
              await Promise.allSettled([
                getLibraryDetail(serial, namespace, controller.signal),
                listLogicalLibraries(serial, namespace, controller.signal),
                initialInvState === 'uncollected'
                  ? Promise.resolve(null)
                  : listDrives(serial, namespace, undefined, controller.signal),
                initialInvState === 'uncollected'
                  ? Promise.resolve(null)
                  : fetchAllTapesForLibrary(serial, namespace, controller.signal),
                fetchAllPoolsForLibrary(serial, namespace, controller.signal),
                listTasks(serial, namespace, undefined, 20, controller.signal),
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

            const tapes: EnrichedTape[] =
              tapesOk && tapesRes.value ? tapesRes.value.items : [];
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

  const handleRefresh = useCallback(async () => {
    // Re-queries saved data only, NEVER triggers device rescan (AC03)
    await refreshAll();
    await loadOverviewData(scopedLibraries);
  }, [loadOverviewData, refreshAll, scopedLibraries]);

  const stats = useMemo(
    () => computeOverviewAggregate(scopedLibraries, loadedBySerial, failedSerials),
    [failedSerials, loadedBySerial, scopedLibraries],
  );

  const scopeValue = selectedLibrary ?? ALL_LIBRARIES;
  const activeScopeForNav = useMemo(
    () => ({ librarySerial: scopeValue }),
    [scopeValue],
  );

  const isBusy = ctxLoading || dataLoading;
  const hasPartialFailure =
    stats.failedPhysicalLibraries > 0 && stats.loadedPhysicalLibraries > 0;
  const hasAllFailure =
    stats.totalPhysicalLibraries > 0 &&
    stats.failedPhysicalLibraries === stats.totalPhysicalLibraries;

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
      render: (_, task) => formatTaskKind(task),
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
      render: (op: string) => <MonoText copyable>{op}</MonoText>,
    },
  ];

  const renderMetricValue = (
    value: number | null,
    options?: { uncollectedText?: string },
  ): string | number => {
    if (stats.allUncollected && options?.uncollectedText) {
      return options.uncollectedText;
    }
    if (value === null) {
      return '—';
    }
    return value;
  };

  return (
    <Space direction="vertical" size={16} style={{ width: '100%' }}>
      <PageHeaderBar
        title="首页概览"
        breadcrumbs={[{ title: '首页概览' }]}
        subtitle="汇总当前范围内的物理带库、逻辑带库、驱动器、磁带、磁带池与管理任务状态"
        inventoryCollectedAt={stats.latestInventoryCollectedAt}
        inventoryState={stats.aggregateInventoryState}
        pageRefreshedAt={localRefreshedAt ?? pageRefreshedAt}
        refreshing={isBusy}
        onRefresh={() => void handleRefresh()}
        extra={
          <Select
            aria-label="物理带库范围筛选"
            style={{ minWidth: 200 }}
            value={scopeValue}
            onChange={(val) => selectLibrary(val)}
            options={[
              { label: '全部物理带库', value: ALL_LIBRARIES },
              ...libraries.map((lib) => ({
                label: getLibraryDisplayName(lib),
                value: lib.library_serial,
              })),
            ]}
          />
        }
      />

      {ctxError && (
        <Alert
          type="error"
          showIcon
          message="加载物理带库列表失败"
          description={ctxError}
          action={
            <Button size="small" onClick={() => void handleRefresh()}>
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
          message="当前展示为部分数据（已加载前 1000 条记录）"
          description="资源数量超过单次概览加载上限，完整明细请进入对应资源列表页查看。"
        />
      )}

      <Spin spinning={isBusy && stats.loadedPhysicalLibraries === 0}>
        {/* 6 Clickable Metric Cards */}
        <Row gutter={[16, 16]}>
          <Col xs={24} sm={12} md={8} lg={4}>
            <Card
              hoverable
              size="small"
              data-testid="metric-card-libraries"
              onClick={() => navigateWithScope('/libraries', activeScopeForNav)}
            >
              <Statistic
                title="物理带库"
                value={stats.totalPhysicalLibraries}
                prefix={<DatabaseOutlined />}
              />
            </Card>
          </Col>

          <Col xs={24} sm={12} md={8} lg={4}>
            <Card
              hoverable
              size="small"
              data-testid="metric-card-logical-libraries"
              onClick={() => navigateWithScope('/logical-libraries', activeScopeForNav)}
            >
              <Statistic
                title="逻辑带库"
                value={stats.logicalLibraryCount !== null ? stats.logicalLibraryCount : '—'}
                prefix={<AppstoreOutlined />}
              />
            </Card>
          </Col>

          <Col xs={24} sm={12} md={8} lg={4}>
            <Card
              hoverable
              size="small"
              data-testid="metric-card-drives"
              onClick={() => navigateWithScope('/drives', activeScopeForNav)}
            >
              <Statistic
                title="驱动器"
                value={renderMetricValue(stats.driveCount, { uncollectedText: '未采集' })}
                prefix={<HddOutlined />}
              />
            </Card>
          </Col>

          <Col xs={24} sm={12} md={8} lg={4}>
            <Card
              hoverable
              size="small"
              data-testid="metric-card-tapes"
              onClick={() => navigateWithScope('/tapes', activeScopeForNav)}
            >
              <Statistic
                title="库存磁带"
                value={renderMetricValue(stats.inventoryTapeCount, { uncollectedText: '未采集' })}
                prefix={<InboxOutlined />}
              />
            </Card>
          </Col>

          <Col xs={24} sm={12} md={8} lg={4}>
            <Card
              hoverable
              size="small"
              data-testid="metric-card-pools"
              onClick={() => navigateWithScope('/pools', activeScopeForNav)}
            >
              <Statistic
                title="普通磁带池"
                value={stats.ordinaryPoolCount !== null ? stats.ordinaryPoolCount : '—'}
              />
            </Card>
          </Col>

          <Col xs={24} sm={12} md={8} lg={4}>
            <Card
              hoverable
              size="small"
              data-testid="metric-card-tasks"
              onClick={() => navigateWithScope('/tasks', activeScopeForNav)}
            >
              <Statistic
                title="运行中管理任务"
                value={stats.runningTaskCount}
                prefix={<PlayCircleOutlined />}
              />
            </Card>
          </Col>
        </Row>

        <div style={{ marginTop: 8 }}>
          <Typography.Text type="secondary" style={{ fontSize: 12 }}>
            说明：多副本池引用底层普通磁带池，在「磁带池」页单独管理，不计入普通磁带池数量，也不重复计入物理容量。
          </Typography.Text>
        </div>

        {/* 4 Middle Overview Cards */}
        <Row gutter={[16, 16]} style={{ marginTop: 16 }}>
          {/* 1. Data Tape Capacity */}
          <Col xs={24} lg={12}>
            <Card title="数据带容量" size="small" data-testid="overview-card-capacity">
              {stats.allUncollected ? (
                <Space direction="vertical" size={8} style={{ width: '100%' }}>
                  <Typography.Text strong>未采集</Typography.Text>
                  <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                    当前范围内物理带库尚未完成库存采集，无法统计数据带容量（不按 LTO 型号推算）。
                  </Typography.Text>
                </Space>
              ) : (
                <Space direction="vertical" size={10} style={{ width: '100%' }}>
                  <Row gutter={16}>
                    <Col span={8}>
                      <Statistic
                        title="已知可用总容量"
                        value={
                          stats.capacity.validTapeCount > 0
                            ? formatCapacityBytes(stats.capacity.totalUsableBytes, 'decimal')
                            : '—'
                        }
                      />
                    </Col>
                    <Col span={8}>
                      <Statistic
                        title="已知已用容量"
                        value={
                          stats.capacity.validTapeCount > 0
                            ? formatCapacityBytes(stats.capacity.totalUsedBytes, 'decimal')
                            : '—'
                        }
                      />
                    </Col>
                    <Col span={8}>
                      <Statistic
                        title="容量使用率"
                        value={
                          stats.capacity.utilizationPercent !== null
                            ? `${stats.capacity.utilizationPercent.toFixed(1)}%`
                            : '—'
                        }
                      />
                    </Col>
                  </Row>

                  {stats.capacity.utilizationPercent !== null && (
                    <Progress
                      percent={Number(stats.capacity.utilizationPercent.toFixed(1))}
                      size="small"
                      showInfo={false}
                    />
                  )}

                  <Typography.Text style={{ fontSize: 13 }}>
                    {stats.capacity.totalObservedDataTapes > 0
                      ? `已采集 ${stats.capacity.validTapeCount}/${stats.capacity.totalObservedDataTapes} 盘，仅统计这 ${stats.capacity.validTapeCount} 盘`
                      : '暂无在库数据带'}
                  </Typography.Text>
                  <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                    默认采用十进制 GB/TB，已排除清洗带，不按 LTO 型号推算容量；逻辑带库与多副本池不重复计数。
                  </Typography.Text>
                </Space>
              )}
            </Card>
          </Col>

          {/* 2. Tape Allocation */}
          <Col xs={24} lg={12}>
            <Card title="磁带分配" size="small" data-testid="overview-card-allocation">
              {stats.allUncollected ? (
                <Space direction="vertical" size={8} style={{ width: '100%' }}>
                  <Typography.Text strong>未采集</Typography.Text>
                  <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                    当前范围内物理带库尚未完成库存采集。
                  </Typography.Text>
                </Space>
              ) : (
                <Space direction="vertical" size={10} style={{ width: '100%' }}>
                  <Row gutter={12}>
                    <Col span={6}>
                      <Statistic title="已分池" value={stats.tapeAllocation.pooledData} />
                    </Col>
                    <Col span={6}>
                      <Statistic title="未分池" value={stats.tapeAllocation.unpooledData} />
                    </Col>
                    <Col span={6}>
                      <Statistic
                        title="归属未知"
                        value={stats.tapeAllocation.unknownOwnershipData}
                      />
                    </Col>
                    <Col span={6}>
                      <Statistic title="清洗带（单列）" value={stats.tapeAllocation.cleaningObserved} />
                    </Col>
                  </Row>
                  <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                    分配统计仅包含本次观测到的在库数据带，清洗带单独统计。
                    {stats.tapeAllocation.notObservedPooled > 0
                      ? ` 另有 ${stats.tapeAllocation.notObservedPooled} 盘已分池磁带本次未发现（不计入在库数量，可在磁带页查看）。`
                      : ''}
                  </Typography.Text>
                </Space>
              )}
            </Card>
          </Col>

          {/* 3. Drive Mount Status */}
          <Col xs={24} lg={12}>
            <Card title="驱动器装载" size="small" data-testid="overview-card-drives">
              {stats.allUncollected ? (
                <Space direction="vertical" size={8} style={{ width: '100%' }}>
                  <Typography.Text strong>未采集</Typography.Text>
                  <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                    当前范围内物理带库尚未完成库存采集。
                  </Typography.Text>
                </Space>
              ) : (
                <Row gutter={16}>
                  <Col span={8}>
                    <Statistic title="已装带" value={stats.driveMount.loaded} />
                  </Col>
                  <Col span={8}>
                    <Statistic title="空闲" value={stats.driveMount.empty} />
                  </Col>
                  <Col span={8}>
                    <Statistic title="未知" value={stats.driveMount.unknown} />
                  </Col>
                </Row>
              )}
            </Card>
          </Col>

          {/* 4. Storage Slots & Shared I/E Slots */}
          <Col xs={24} lg={12}>
            <Card title="存储槽与共享 I/E 槽占用" size="small" data-testid="overview-card-slots">
              <Space direction="vertical" size={10} style={{ width: '100%' }}>
                <div
                  style={{
                    display: 'flex',
                    justifyContent: 'space-between',
                    alignItems: 'center',
                  }}
                >
                  <Typography.Text strong>存储槽占用</Typography.Text>
                  <Typography.Text data-testid="storage-slot-summary">
                    {!stats.storageSlots.collected
                      ? '未采集'
                      : stats.storageSlots.occupied !== null && stats.storageSlots.total !== null
                        ? `已占用 ${stats.storageSlots.occupied} / 共 ${stats.storageSlots.total}`
                        : stats.storageSlots.total !== null
                          ? `共 ${stats.storageSlots.total}（占用数未知）`
                          : '—'}
                  </Typography.Text>
                </div>

                <Divider style={{ margin: '4px 0' }} />

                <div
                  style={{
                    display: 'flex',
                    justifyContent: 'space-between',
                    alignItems: 'center',
                  }}
                >
                  <Space size={6}>
                    <Typography.Text strong>共享 I/E 槽占用</Typography.Text>
                    <Tag style={{ marginInlineEnd: 0 }}>物理带库共用</Tag>
                  </Space>
                  <Typography.Text data-testid="shared-ie-slot-summary">
                    {!stats.sharedIeSlots.collected
                      ? '—'
                      : stats.sharedIeSlots.occupied !== null && stats.sharedIeSlots.total !== null
                        ? `已占用 ${stats.sharedIeSlots.occupied} / 共 ${stats.sharedIeSlots.total}`
                        : stats.sharedIeSlots.total !== null
                          ? `共 ${stats.sharedIeSlots.total}`
                          : '—'}
                  </Typography.Text>
                </div>

                {!stats.sharedIeSlots.collected ? (
                  <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                    暂无共享进出口库存信息
                  </Typography.Text>
                ) : (
                  <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                    存储槽与共享 I/E 槽分别统计；共享 I/E 按物理带库去重，不随逻辑带库数量累加。
                  </Typography.Text>
                )}
              </Space>
            </Card>
          </Col>
        </Row>

        {/* Bottom: Recent Tasks */}
        <Card
          title="最近任务"
          size="small"
          style={{ marginTop: 16 }}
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
              description="暂无最近管理任务"
            />
          ) : (
            <Table<ManagementTask>
              rowKey={(task) => `${task.library_serial}-${task.epoch}-${task.operation}`}
              columns={recentTaskColumns}
              dataSource={stats.recentTasks}
              pagination={false}
              size="small"
            />
          )}
        </Card>
      </Spin>
    </Space>
  );
};

export default OverviewPage;
