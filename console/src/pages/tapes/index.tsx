import React, { useCallback, useEffect, useMemo, useState } from 'react';
import {
  Alert,
  Button,
  Card,
  Dropdown,
  Input,
  Segmented,
  Select,
  Space,
  Table,
  Tag,
  Typography,
} from 'antd';
import type { ColumnsType } from 'antd/es/table';
import type { MenuProps } from 'antd';
import { DownOutlined, ReloadOutlined } from '@ant-design/icons';
import { MonoText } from '@/components/MonoText';
import { StatusPill } from '@/components/StatusPill';
import { useLibraryContext } from '@/context/LibraryContext';
import { useTaskTracker } from '@/context/TaskTrackerContext';
import { formatApiError } from '@/services/http';
import type { SubmitStatefulActionParams } from '@/services/pendingIntents';
import {
  buildOnlineTapeMutation,
  buildValidateTapeMutation,
  formatCapacityBytes,
  listFilterLogicalLibraries,
  listFilterPools,
  listLibraryTapes,
  listPoolTapes,
  resolveTapePoolId,
  resolveTapePoolName,
  resolveTapeRevision,
  resolveTapeVolumeUuid,
} from '@/services/tapesApi';
import type {
  CapacityUnit,
  EnrichedTape,
  TapeLogicalLibrarySummary,
  TapePoolSummary,
} from '@/services/tapesApi';
import { TapeActionDrawers } from './TapeActionDrawers';
import {
  formatTapeLocation,
  getTapeStatusMeta,
  TapeDetailDrawer,
} from './TapeDetailDrawer';
import type { TapeActionType } from './TapeDetailDrawer';

type StatusFilterValue = 'all' | 'ok' | 'warning_error' | 'offline' | 'blacklisted' | 'unassigned';

const TapesPage: React.FC = () => {
  const { selectedLibrary, namespace, epoch, contextLoading, isReadOnly } = useLibraryContext();
  const { submitManagedMutation, subscribeTaskTerminal } = useTaskTracker();

  // Filter & display state
  const [selectedPool, setSelectedPool] = useState<string>('');
  const [selectedLogicalLibrary, setSelectedLogicalLibrary] = useState<string>('');
  const [statusFilter, setStatusFilter] = useState<StatusFilterValue>('all');
  const [searchText, setSearchText] = useState<string>('');
  const [unit, setUnit] = useState<CapacityUnit>('decimal');

  // Filter dropdown options
  const [pools, setPools] = useState<TapePoolSummary[]>([]);
  const [logicalLibraries, setLogicalLibraries] = useState<TapeLogicalLibrarySummary[]>([]);

  // Inventory list & cursor pagination state
  const [tapes, setTapes] = useState<EnrichedTape[]>([]);
  const [loading, setLoading] = useState<boolean>(false);
  const [listError, setListError] = useState<string | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);
  const [cursorStack, setCursorStack] = useState<Array<string | undefined>>([undefined]);
  const [nextCursor, setNextCursor] = useState<string | null>(null);

  // Detail drawer & action drawers state
  const [detailTape, setDetailTape] = useState<EnrichedTape | null>(null);
  const [activeAction, setActiveAction] = useState<{
    type: TapeActionType;
    tape: EnrichedTape;
  } | null>(null);
  const [submitting, setSubmitting] = useState<boolean>(false);

  const currentCursor = cursorStack[cursorStack.length - 1];

  // Reset filters and pagination when active physical library changes
  useEffect(() => {
    setSelectedPool('');
    setSelectedLogicalLibrary('');
    setCursorStack([undefined]);
    setNextCursor(null);
    setDetailTape(null);
    setActiveAction(null);
    setActionError(null);
  }, [selectedLibrary]);

  // Load logical libraries dropdown
  useEffect(() => {
    if (!selectedLibrary || !namespace) {
      setLogicalLibraries([]);
      return undefined;
    }
    const controller = new AbortController();
    void listFilterLogicalLibraries(selectedLibrary, namespace, controller.signal)
      .then((res) => {
        if (!controller.signal.aborted) {
          setLogicalLibraries(res.items ?? []);
        }
      })
      .catch(() => {
        if (!controller.signal.aborted) {
          setLogicalLibraries([]);
        }
      });
    return () => controller.abort();
  }, [selectedLibrary, namespace]);

  // Load pools dropdown (scoped by logical library when selected)
  useEffect(() => {
    if (!selectedLibrary || !namespace) {
      setPools([]);
      return undefined;
    }
    const controller = new AbortController();
    void listFilterPools(
      selectedLibrary,
      namespace,
      selectedLogicalLibrary || undefined,
      controller.signal,
    )
      .then((res) => {
        if (!controller.signal.aborted) {
          setPools(res.items ?? []);
        }
      })
      .catch(() => {
        if (!controller.signal.aborted) {
          setPools([]);
        }
      });
    return () => controller.abort();
  }, [selectedLibrary, namespace, selectedLogicalLibrary]);

  const fetchTapes = useCallback(
    async (signal?: AbortSignal) => {
      if (!selectedLibrary || !namespace) {
        setTapes([]);
        setNextCursor(null);
        return;
      }
      setLoading(true);
      setListError(null);
      try {
        const res = selectedPool
          ? await listPoolTapes(selectedLibrary, namespace, selectedPool, {
              logicalLibrary: selectedLogicalLibrary || undefined,
              after: currentCursor,
              limit: 100,
              signal,
            })
          : await listLibraryTapes(selectedLibrary, namespace, {
              logicalLibrary: selectedLogicalLibrary || undefined,
              after: currentCursor,
              limit: 100,
              signal,
            });
        if (!signal?.aborted) {
          setTapes(res.items ?? []);
          setNextCursor(res.next ?? null);
        }
      } catch (err) {
        if (!signal?.aborted) {
          setListError(formatApiError(err));
        }
      } finally {
        if (!signal?.aborted) {
          setLoading(false);
        }
      }
    },
    [selectedLibrary, namespace, selectedPool, selectedLogicalLibrary, currentCursor],
  );

  useEffect(() => {
    const controller = new AbortController();
    void fetchTapes(controller.signal);
    return () => controller.abort();
  }, [fetchTapes]);

  // Auto-refresh list when a tracked management task reaches terminal state
  useEffect(() => {
    return subscribeTaskTerminal((task) => {
      if (task.library_serial === selectedLibrary) {
        void fetchTapes();
      }
    });
  }, [subscribeTaskTerminal, selectedLibrary, fetchTapes]);

  const handleSubmitMutation = useCallback(
    async (params: SubmitStatefulActionParams) => {
      setSubmitting(true);
      setActionError(null);
      try {
        await submitManagedMutation(params);
      } catch (err) {
        setActionError(formatApiError(err));
      } finally {
        setSubmitting(false);
      }
    },
    [submitManagedMutation],
  );

  const handleTriggerAction = useCallback(
    (action: TapeActionType, tape: EnrichedTape) => {
      if (!selectedLibrary || !namespace) {
        return;
      }
      if (epoch === null) {
        setActionError('当前物理带库管理代次未就绪，请等待上下文加载完成后重试');
        return;
      }
      const poolId = resolveTapePoolId(tape);
      const volumeUuid = resolveTapeVolumeUuid(tape);
      const revision = resolveTapeRevision(tape);

      if (action === 'online' || action === 'validate') {
        if (!poolId || !volumeUuid || revision === null) {
          setActionError('该操作仅支持已分池且具备卷 UUID 与有效修订号的磁带');
          return;
        }
        const spec =
          action === 'online'
            ? buildOnlineTapeMutation({
                serial: selectedLibrary,
                namespace,
                epoch,
                barcode: tape.barcode,
                pool: poolId,
                volume: volumeUuid,
                revision,
                logicalLibrary: selectedLogicalLibrary || undefined,
              })
            : buildValidateTapeMutation({
                serial: selectedLibrary,
                namespace,
                epoch,
                barcode: tape.barcode,
                pool: poolId,
                volume: volumeUuid,
                revision,
                logicalLibrary: selectedLogicalLibrary || undefined,
              });
        void handleSubmitMutation(spec);
        return;
      }

      setActiveAction({ type: action, tape });
    },
    [selectedLibrary, namespace, epoch, selectedLogicalLibrary, handleSubmitMutation],
  );

  const filteredTapes = useMemo(() => {
    const keyword = searchText.trim().toLowerCase();
    const activeLL =
      selectedLogicalLibrary && !selectedPool
        ? logicalLibraries.find((ll) => ll.id === selectedLogicalLibrary)
        : undefined;
    const allowedPoolIds =
      selectedLogicalLibrary && !selectedPool ? new Set(pools.map((p) => p.id)) : null;
    const allowedStorageSlots = activeLL?.resources?.storage_slots
      ? new Set(activeLL.resources.storage_slots)
      : null;
    const allowedIeSlots = activeLL?.resources?.ie_slots
      ? new Set(activeLL.resources.ie_slots)
      : null;
    const allowedDrives = activeLL?.resources?.drives
      ? new Set(activeLL.resources.drives)
      : null;

    return tapes.filter((tape) => {
      const poolId = resolveTapePoolId(tape);
      const poolName = resolveTapePoolName(tape) ?? '';

      if (selectedLogicalLibrary && !selectedPool) {
        if (poolId) {
          if (allowedPoolIds && !allowedPoolIds.has(poolId)) {
            return false;
          }
        } else {
          const kind = tape.location_kind;
          const addr = tape.address;
          const locDrive =
            tape.location && typeof tape.location.drive_serial === 'string'
              ? tape.location.drive_serial
              : tape.location && typeof tape.location.serial === 'string'
                ? tape.location.serial
                : null;
          const inStorageSlot =
            kind === 'homeslot' &&
            typeof addr === 'number' &&
            Boolean(allowedStorageSlots?.has(addr));
          const inIeSlot =
            kind === 'ieslot' && typeof addr === 'number' && Boolean(allowedIeSlots?.has(addr));
          const inDrive =
            kind === 'drive' && Boolean(locDrive && allowedDrives?.has(locDrive));
          if (!inStorageSlot && !inIeSlot && !inDrive) {
            return false;
          }
        }
      }

      const isBlacklisted = Boolean(tape.blacklisted || tape.assignment?.blacklisted);
      const isOffline =
        tape.offline === true || tape.online === false || tape.assignment?.online === false;
      const status = (tape.status ?? '').toLowerCase();

      if (statusFilter === 'ok' && (status !== 'ok' || isBlacklisted || isOffline)) {
        return false;
      }
      if (
        statusFilter === 'warning_error' &&
        !['warning', 'degraded', 'error'].includes(status)
      ) {
        return false;
      }
      if (statusFilter === 'offline' && !isOffline) {
        return false;
      }
      if (statusFilter === 'blacklisted' && !isBlacklisted) {
        return false;
      }
      if (statusFilter === 'unassigned' && poolId) {
        return false;
      }

      if (keyword) {
        const hay = `${tape.barcode} ${poolName} ${poolId ?? ''}`.toLowerCase();
        if (!hay.includes(keyword)) {
          return false;
        }
      }
      return true;
    });
  }, [tapes, statusFilter, searchText, selectedLogicalLibrary, selectedPool, logicalLibraries, pools]);

  const columns: ColumnsType<EnrichedTape> = useMemo(
    () => [
      {
        title: '条码',
        dataIndex: 'barcode',
        key: 'barcode',
        width: 150,
        render: (barcode: string, record) => (
          <Button
            type="link"
            style={{ padding: 0, height: 'auto' }}
            onClick={() => setDetailTape(record)}
          >
            <MonoText>{barcode}</MonoText>
          </Button>
        ),
      },
      {
        title: '位置 / 槽位',
        key: 'location',
        width: 140,
        render: (_, record) => <span>{formatTapeLocation(record)}</span>,
      },
      {
        title: '所属存储池',
        key: 'pool',
        width: 180,
        render: (_, record) => {
          const poolId = resolveTapePoolId(record);
          const poolName = resolveTapePoolName(record);
          if (!poolId) {
            return <Tag>未分池</Tag>;
          }
          return (
            <Space direction="vertical" size={0}>
              <span>{poolName ?? '-'}</span>
              <Typography.Text type="secondary" style={{ fontSize: 11 }}>
                <MonoText>{poolId.slice(0, 8)}…</MonoText>
              </Typography.Text>
            </Space>
          );
        },
      },
      {
        title: '状态',
        key: 'status',
        width: 120,
        render: (_, record) => {
          const meta = getTapeStatusMeta(record);
          return <StatusPill tone={meta.tone}>{meta.label}</StatusPill>;
        },
      },
      {
        title: `容量（${unit === 'binary' ? 'TiB/GiB' : 'TB/GB'}）`,
        key: 'capacity',
        width: 220,
        render: (_, record) => (
          <Space direction="vertical" size={0}>
            <MonoText>
              {formatCapacityBytes(record.used, unit)} / {formatCapacityBytes(record.usable, unit)}
            </MonoText>
            <Typography.Text type="secondary" style={{ fontSize: 12 }}>
              剩余 {formatCapacityBytes(record.available, unit)}
            </Typography.Text>
          </Space>
        ),
      },
      {
        title: '操作',
        key: 'actions',
        width: 320,
        render: (_, record) => {
          const isPooled = Boolean(resolveTapePoolId(record));
          const moreItems: MenuProps['items'] = isPooled
            ? [
                {
                  key: 'online',
                  label: '上线 (Online)',
                  onClick: () => handleTriggerAction('online', record),
                },
                {
                  key: 'set',
                  label: '属性设置 (Set)',
                  onClick: () => handleTriggerAction('set', record),
                },
                {
                  key: 'import',
                  label: '导入索引 (Import)',
                  onClick: () => handleTriggerAction('import', record),
                },
                {
                  key: 'assign',
                  label: '重新分配/格式化 (Assign)',
                  onClick: () => handleTriggerAction('assign', record),
                },
                { type: 'divider' },
                {
                  key: 'unassign',
                  label: '退池 (Unassign)',
                  onClick: () => handleTriggerAction('unassign', record),
                },
              ]
            : [];

          return (
            <Space size={4} wrap>
              <Button size="small" onClick={() => setDetailTape(record)}>
                详情
              </Button>
              <Button
                size="small"
                disabled={isReadOnly}
                onClick={() => handleTriggerAction('move', record)}
              >
                移动
              </Button>
              {!isPooled ? (
                <Button
                  size="small"
                  type="primary"
                  disabled={isReadOnly}
                  onClick={() => handleTriggerAction('assign', record)}
                >
                  入池
                </Button>
              ) : (
                <>
                  <Button
                    size="small"
                    disabled={isReadOnly}
                    onClick={() => handleTriggerAction('offline', record)}
                  >
                    下线
                  </Button>
                  <Button
                    size="small"
                    disabled={isReadOnly}
                    onClick={() => handleTriggerAction('validate', record)}
                  >
                    校验
                  </Button>
                  <Button
                    size="small"
                    danger
                    disabled={isReadOnly}
                    onClick={() => handleTriggerAction('reclaim', record)}
                  >
                    回收
                  </Button>
                  <Dropdown menu={{ items: moreItems }} trigger={['click']} disabled={isReadOnly}>
                    <Button size="small" disabled={isReadOnly}>
                      更多 <DownOutlined />
                    </Button>
                  </Dropdown>
                </>
              )}
            </Space>
          );
        },
      },
    ],
    [unit, isReadOnly, handleTriggerAction],
  );

  const handlePoolFilterChange = (val: string) => {
    setSelectedPool(val);
    setCursorStack([undefined]);
  };

  const handleLogicalLibraryChange = (val: string) => {
    setSelectedLogicalLibrary(val);
    setSelectedPool('');
    setCursorStack([undefined]);
  };

  const handleNextPage = () => {
    if (nextCursor) {
      setCursorStack((prev) => [...prev, nextCursor]);
    }
  };

  const handlePrevPage = () => {
    setCursorStack((prev) => (prev.length > 1 ? prev.slice(0, -1) : prev));
  };

  return (
    <Space direction="vertical" size={16} style={{ width: '100%' }}>
      <Card
        style={{ borderColor: '#e0e7ef', borderRadius: 6 }}
        title={
          <Space>
            <span>磁带管理</span>
            <Typography.Text type="secondary" style={{ fontSize: 13, fontWeight: 400 }}>
              物理带库：<MonoText>{selectedLibrary ?? '-'}</MonoText>
            </Typography.Text>
          </Space>
        }
        extra={
          <Space wrap>
            <Segmented
              value={unit}
              onChange={(val) => setUnit(val as CapacityUnit)}
              options={[
                { label: '十进制 (TB/GB)', value: 'decimal' },
                { label: '二进制 (TiB/GiB)', value: 'binary' },
              ]}
            />
            <Button
              icon={<ReloadOutlined />}
              onClick={() => void fetchTapes()}
              loading={loading}
            >
              刷新
            </Button>
          </Space>
        }
      >
        <Space direction="vertical" size={14} style={{ width: '100%' }}>
          {/* Filter toolbar */}
          <Space wrap size={12} style={{ width: '100%' }}>
            <Select
              aria-label="按逻辑带库筛选"
              style={{ minWidth: 180 }}
              value={selectedLogicalLibrary}
              onChange={handleLogicalLibraryChange}
              options={[
                { value: '', label: '全部逻辑带库' },
                ...logicalLibraries.map((ll) => ({ value: ll.id, label: ll.name })),
              ]}
            />
            <Select
              aria-label="按存储池筛选"
              style={{ minWidth: 180 }}
              value={selectedPool}
              onChange={handlePoolFilterChange}
              options={[
                { value: '', label: '全部存储池' },
                ...pools.map((p) => ({ value: p.id, label: p.name })),
              ]}
            />
            <Select
              aria-label="按状态筛选"
              style={{ minWidth: 150 }}
              value={statusFilter}
              onChange={(val) => setStatusFilter(val as StatusFilterValue)}
              options={[
                { value: 'all', label: '全部状态' },
                { value: 'ok', label: '正常' },
                { value: 'warning_error', label: '告警 / 异常' },
                { value: 'offline', label: '已下线' },
                { value: 'blacklisted', label: '已拉黑' },
                { value: 'unassigned', label: '未分池' },
              ]}
            />
            <Input
              allowClear
              style={{ width: 220 }}
              value={searchText}
              onChange={(e) => setSearchText(e.target.value)}
              placeholder="搜索条码或存储池..."
            />
          </Space>

          {listError && (
            <Alert
              type="error"
              showIcon
              message="加载磁带库存失败"
              description={listError}
              closable
              onClose={() => setListError(null)}
            />
          )}

          {actionError && (
            <Alert
              type="error"
              showIcon
              message="磁带生命周期操作失败"
              description={actionError}
              closable
              onClose={() => setActionError(null)}
            />
          )}

          <Table<EnrichedTape>
            rowKey="barcode"
            columns={columns}
            dataSource={filteredTapes}
            loading={loading || contextLoading}
            pagination={false}
            size="middle"
            scroll={{ x: 1080 }}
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
              当前页显示 {filteredTapes.length} / {tapes.length} 盘磁带（第 {cursorStack.length} 页）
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
        </Space>
      </Card>

      <TapeDetailDrawer
        open={Boolean(detailTape)}
        tape={detailTape}
        librarySerial={selectedLibrary}
        namespace={namespace}
        logicalLibrary={selectedLogicalLibrary || undefined}
        unit={unit}
        isReadOnly={isReadOnly}
        onClose={() => setDetailTape(null)}
        onTriggerAction={(action, tape) => {
          setDetailTape(null);
          handleTriggerAction(action, tape);
        }}
      />

      <TapeActionDrawers
        action={activeAction?.type ?? null}
        tape={activeAction?.tape ?? null}
        librarySerial={selectedLibrary}
        namespace={namespace}
        epoch={epoch}
        logicalLibrary={selectedLogicalLibrary || undefined}
        pools={pools}
        submitting={submitting}
        onClose={() => setActiveAction(null)}
        onSubmitMutation={handleSubmitMutation}
      />
    </Space>
  );
};

export default TapesPage;
