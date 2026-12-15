import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  Alert,
  Button,
  Card,
  Col,
  Input,
  Row,
  Space,
  Statistic,
  Table,
  Tag,
  Tooltip,
  Typography,
  message,
} from 'antd';
import type { ColumnsType } from 'antd/es/table';
import { PlusOutlined, SearchOutlined } from '@ant-design/icons';
import { DestructiveConfirmModal } from '@/components/DestructiveConfirmModal';
import { MonoText } from '@/components/MonoText';
import { PageHeaderBar } from '@/components/PageHeaderBar';
import { StatusPill } from '@/components/StatusPill';
import { ALL_LIBRARIES, useLibraryContext } from '@/context/LibraryContext';
import { useTaskTracker } from '@/context/TaskTrackerContext';
import { formatUserFacingError } from '@/services/http';
import {
  buildDeleteLogicalLibraryAction,
  extractConflictSummary,
  getLogicalLibrary,
  getLogicalLibraryPoolCount,
  listLogicalLibraries,
  resolveInventoryCollectedAt,
  resolveInventoryState,
} from '@/services/logicalLibrariesApi';
import type {
  LogicalLibraryChangeReceipt,
  LogicalLibraryDetailResponse,
  LogicalLibraryListResponse,
  LogicalLibraryRecord,
} from '@/services/logicalLibrariesApi';
import { generateOperationUuid } from '@/services/tasksApi';
import type { LibrarySummary } from '@/services/types';
import { LogicalLibraryDetailDrawer } from './LogicalLibraryDetailDrawer';
import {
  LogicalLibraryFormDrawer,
  type LogicalLibraryTargetContext,
} from './LogicalLibraryFormDrawer';
import { LogicalLibraryReceiptDrawer } from './LogicalLibraryReceiptDrawer';

interface LogicalLibraryRow extends LogicalLibraryRecord {
  _librarySerial: string;
  _libraryName: string;
  _namespace: string;
}

function getLibraryDisplayName(lib?: LibrarySummary | null, fallbackSerial?: string): string {
  if (!lib) {
    return fallbackSerial ?? '—';
  }
  return lib.name && lib.name.trim() ? lib.name : lib.library_serial;
}

function renderPreviewList(items: (string | number)[], emptyText: string, maxItems = 6) {
  if (items.length === 0) {
    return (
      <Typography.Text type="secondary" style={{ fontSize: 12 }}>
        {emptyText}
      </Typography.Text>
    );
  }
  const visible = items.slice(0, maxItems);
  const rest = items.length - visible.length;
  return (
    <Space size={[4, 4]} wrap style={{ marginTop: 8 }}>
      {visible.map((item) => (
        <Tag key={String(item)} style={{ marginInlineEnd: 0 }}>
          <MonoText>{String(item)}</MonoText>
        </Tag>
      ))}
      {rest > 0 && <Tag>+{rest}</Tag>}
    </Space>
  );
}

const LogicalLibrariesPage: React.FC = () => {
  const {
    libraries,
    selectedLibrary,
    isAllLibraries,
    selectedLibrarySerial,
    activeLibrary,
    namespace,
    contextsByLibrary,
    contextLoading,
    isReadOnly,
    getContextForLibrary,
    navigateWithScope,
    openSharedIeDrawer,
  } = useLibraryContext();
  const { submitManagedMutation } = useTaskTracker();

  const [listByLibrary, setListByLibrary] = useState<
    Record<string, { data: LogicalLibraryListResponse; namespace: string }>
  >({});
  const [failedLibraries, setFailedLibraries] = useState<string[]>([]);
  const [loading, setLoading] = useState(false);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [pageRefreshedAt, setPageRefreshedAt] = useState<string | null>(null);
  const [searchText, setSearchText] = useState('');

  // Detail drawer state
  const [detailOpen, setDetailOpen] = useState(false);
  const [detailRow, setDetailRow] = useState<LogicalLibraryRow | null>(null);
  const [detailData, setDetailData] = useState<LogicalLibraryDetailResponse | null>(null);
  const [detailLoading, setDetailLoading] = useState(false);
  const [detailError, setDetailError] = useState<string | null>(null);

  // Create / Edit drawer state
  const [formOpen, setFormOpen] = useState(false);
  const [formMode, setFormMode] = useState<'create' | 'edit'>('create');
  const [editingRow, setEditingRow] = useState<LogicalLibraryRow | null>(null);

  // Delete confirm modal state
  const [deleteTarget, setDeleteTarget] = useState<LogicalLibraryRow | null>(null);
  const [deleteOpUuid, setDeleteOpUuid] = useState<string>('');
  const [deleting, setDeleting] = useState(false);
  const [deleteError, setDeleteError] = useState<string | null>(null);

  // Receipt lookup drawer state
  const [receiptOpen, setReceiptOpen] = useState(false);
  const [receiptLibrarySerial, setReceiptLibrarySerial] = useState<string>('');
  const [receiptNamespace, setReceiptNamespace] = useState<string>('');
  const [receiptInitialId, setReceiptInitialId] = useState<string | undefined>(undefined);
  const [receiptInitialOp, setReceiptInitialOp] = useState<string | undefined>(undefined);
  const [lastOperationById, setLastOperationById] = useState<Record<string, string>>({});

  const fetchSeqRef = useRef(0);
  const detailSeqRef = useRef(0);
  const contextsByLibraryRef = useRef(contextsByLibrary);
  contextsByLibraryRef.current = contextsByLibrary;

  const libraryMap = useMemo(() => {
    const map = new Map<string, LibrarySummary>();
    for (const lib of libraries) {
      map.set(lib.library_serial, lib);
    }
    return map;
  }, [libraries]);

  // Reset transient search/drawers when switching physical library scope (AC02)
  useEffect(() => {
    setSearchText('');
    setDetailOpen(false);
    setDetailRow(null);
    setDetailData(null);
    setDetailError(null);
    setDeleteTarget(null);
    setDeleteError(null);
  }, [selectedLibrary]);

  const fetchSingleLibraryList = useCallback(
    async (serial: string, ns: string, signal?: AbortSignal) => {
      const res = await listLogicalLibraries(serial, ns, signal);
      return { serial, namespace: ns, data: res };
    },
    [],
  );

  const fetchLists = useCallback(
    async (signal?: AbortSignal) => {
      const seq = ++fetchSeqRef.current;

      if (!selectedLibrary) {
        setListByLibrary({});
        setFailedLibraries([]);
        setLoadError(null);
        return;
      }

      if (!isAllLibraries && selectedLibrarySerial) {
        const libSummary = libraryMap.get(selectedLibrarySerial);
        if (libSummary?.logical_partitioning_enabled === false) {
          setListByLibrary({});
          setFailedLibraries([]);
          setLoadError(null);
          setLoading(false);
          setPageRefreshedAt(new Date().toISOString());
          return;
        }
        if (!namespace) {
          setListByLibrary({});
          return;
        }
        setLoading(true);
        setLoadError(null);
        setFailedLibraries([]);
        try {
          const result = await fetchSingleLibraryList(selectedLibrarySerial, namespace, signal);
          if (fetchSeqRef.current !== seq || signal?.aborted) {
            return;
          }
          setListByLibrary({
            [selectedLibrarySerial]: { data: result.data, namespace: result.namespace },
          });
          setPageRefreshedAt(new Date().toISOString());
        } catch (err) {
          if (fetchSeqRef.current !== seq || signal?.aborted) {
            return;
          }
          setLoadError(formatUserFacingError(err));
          setListByLibrary({});
        } finally {
          if (fetchSeqRef.current === seq && !signal?.aborted) {
            setLoading(false);
          }
        }
        return;
      }

      // ALL_LIBRARIES mode: fetch logical libraries across all physical libraries
      if (libraries.length === 0) {
        setListByLibrary({});
        setFailedLibraries([]);
        setLoadError(null);
        return;
      }

      setLoading(true);
      setLoadError(null);
      setFailedLibraries([]);

      const targetLibraries = libraries.filter(
        (lib) => lib.logical_partitioning_enabled !== false,
      );

      if (targetLibraries.length === 0) {
        setListByLibrary({});
        setLoading(false);
        setPageRefreshedAt(new Date().toISOString());
        return;
      }

      const settled = await Promise.allSettled(
        targetLibraries.map(async (lib) => {
          const cachedCtx = contextsByLibraryRef.current[lib.library_serial];
          const ctx = cachedCtx ?? (await getContextForLibrary(lib.library_serial));
          if (!ctx?.namespace) {
            throw new Error('物理带库上下文未就绪');
          }
          return fetchSingleLibraryList(lib.library_serial, ctx.namespace, signal);
        }),
      );

      if (fetchSeqRef.current !== seq || signal?.aborted) {
        return;
      }

      const nextMap: Record<string, { data: LogicalLibraryListResponse; namespace: string }> = {};
      const nextFailed: string[] = [];
      let firstErr: unknown = null;

      settled.forEach((entry, idx) => {
        const serial = targetLibraries[idx].library_serial;
        if (entry.status === 'fulfilled') {
          nextMap[serial] = { data: entry.value.data, namespace: entry.value.namespace };
        } else {
          nextFailed.push(serial);
          if (!firstErr) {
            firstErr = entry.reason;
          }
        }
      });

      setListByLibrary(nextMap);
      setFailedLibraries(nextFailed);
      if (nextFailed.length === targetLibraries.length && firstErr) {
        setLoadError(formatUserFacingError(firstErr));
      }
      setPageRefreshedAt(new Date().toISOString());
      setLoading(false);
    },
    [
      selectedLibrary,
      isAllLibraries,
      selectedLibrarySerial,
      namespace,
      libraries,
      libraryMap,
      getContextForLibrary,
      fetchSingleLibraryList,
    ],
  );

  useEffect(() => {
    const controller = new AbortController();
    void fetchLists(controller.signal);
    return () => {
      controller.abort();
    };
  }, [fetchLists]);

  const refreshLibraryBySerial = useCallback(
    async (serial: string) => {
      const entry = listByLibrary[serial];
      const ns = entry?.namespace || (serial === selectedLibrarySerial ? namespace : null);
      if (!ns) {
        void fetchLists();
        return;
      }
      try {
        const result = await fetchSingleLibraryList(serial, ns);
        setListByLibrary((prev) => ({
          ...prev,
          [serial]: { data: result.data, namespace: result.namespace },
        }));
      } catch {
        // Keep existing state on background refresh failure
      }
    },
    [listByLibrary, selectedLibrarySerial, namespace, fetchLists, fetchSingleLibraryList],
  );

  const singleListEntry =
    !isAllLibraries && selectedLibrarySerial ? listByLibrary[selectedLibrarySerial] ?? null : null;

  const isSinglePartitioningDisabled = useMemo(() => {
    if (isAllLibraries || !selectedLibrarySerial) {
      return false;
    }
    if (activeLibrary?.logical_partitioning_enabled === false) {
      return true;
    }
    if (singleListEntry?.data.logical_partitioning_enabled === false) {
      return true;
    }
    return false;
  }, [isAllLibraries, selectedLibrarySerial, activeLibrary, singleListEntry]);

  const allRows: LogicalLibraryRow[] = useMemo(() => {
    const rows: LogicalLibraryRow[] = [];
    for (const [serial, entry] of Object.entries(listByLibrary)) {
      const lib = libraryMap.get(serial);
      const displayName = getLibraryDisplayName(lib, serial);
      for (const item of entry.data.items ?? []) {
        rows.push({
          ...item,
          library_serial: serial,
          _librarySerial: serial,
          _libraryName: displayName,
          _namespace: entry.namespace,
        });
      }
    }
    return rows;
  }, [listByLibrary, libraryMap]);

  const filteredRows = useMemo(() => {
    const q = searchText.trim().toLowerCase();
    if (!q) {
      return allRows;
    }
    return allRows.filter(
      (item) =>
        item.name.toLowerCase().includes(q) ||
        item.id.toLowerCase().includes(q) ||
        item._librarySerial.toLowerCase().includes(q) ||
        item._libraryName.toLowerCase().includes(q),
    );
  }, [allRows, searchText]);

  // Aggregate unallocated drives and storage slots (ZERO I/E!)
  const unallocatedSummary = useMemo(() => {
    if (!isAllLibraries && selectedLibrarySerial) {
      const unalloc = singleListEntry?.data.unallocated_resources ?? null;
      return {
        hasData: Boolean(unalloc),
        drives: unalloc?.drives ?? [],
        storageSlots: unalloc?.storage_slots ?? [],
      };
    }
    const entries = Object.values(listByLibrary);
    let hasAny = false;
    const drives: string[] = [];
    const storageSlots: number[] = [];
    for (const entry of entries) {
      const unalloc = entry.data.unallocated_resources;
      if (unalloc) {
        hasAny = true;
        drives.push(...unalloc.drives);
        storageSlots.push(...unalloc.storage_slots);
      }
    }
    return {
      hasData: hasAny,
      drives,
      storageSlots,
    };
  }, [isAllLibraries, selectedLibrarySerial, singleListEntry, listByLibrary]);

  // Available target physical libraries for Create/Edit drawer
  const availableFormTargets: LogicalLibraryTargetContext[] = useMemo(() => {
    const targets: LogicalLibraryTargetContext[] = [];
    const candidateLibs =
      !isAllLibraries && selectedLibrarySerial
        ? libraries.filter((lib) => lib.library_serial === selectedLibrarySerial)
        : libraries.filter((lib) => lib.logical_partitioning_enabled !== false);

    for (const lib of candidateLibs) {
      if (lib.logical_partitioning_enabled === false) {
        continue;
      }
      const entry = listByLibrary[lib.library_serial];
      const ns =
        entry?.namespace ||
        contextsByLibrary[lib.library_serial]?.namespace ||
        (lib.library_serial === selectedLibrarySerial ? namespace ?? '' : '');
      if (!ns) {
        continue;
      }
      targets.push({
        librarySerial: lib.library_serial,
        libraryName: getLibraryDisplayName(lib, lib.library_serial),
        namespace: ns,
        listData: entry?.data ?? null,
        librarySummary: lib,
      });
    }
    return targets;
  }, [
    isAllLibraries,
    selectedLibrarySerial,
    libraries,
    listByLibrary,
    contextsByLibrary,
    namespace,
  ]);

  const openDetail = useCallback(async (row: LogicalLibraryRow) => {
    const seq = ++detailSeqRef.current;
    setDetailRow(row);
    setDetailData(null);
    setDetailError(null);
    setDetailOpen(true);
    setDetailLoading(true);
    try {
      const res = await getLogicalLibrary(row._librarySerial, row._namespace, row.id);
      if (detailSeqRef.current !== seq) {
        return;
      }
      setDetailData(res);
    } catch (err) {
      if (detailSeqRef.current !== seq) {
        return;
      }
      setDetailError(formatUserFacingError(err));
    } finally {
      if (detailSeqRef.current === seq) {
        setDetailLoading(false);
      }
    }
  }, []);

  const openCreate = () => {
    setFormMode('create');
    setEditingRow(null);
    setFormOpen(true);
  };

  const openEdit = (row: LogicalLibraryRow) => {
    setFormMode('edit');
    setEditingRow(row);
    setFormOpen(true);
  };

  const openDelete = (row: LogicalLibraryRow) => {
    const poolCount = getLogicalLibraryPoolCount(row);
    if (poolCount !== null && poolCount > 0) {
      setDeleteError(
        `逻辑带库「${row.name}」下仍有 ${poolCount} 个普通磁带池，删除前请先确认无下属磁带池。`,
      );
      return;
    }
    setDeleteTarget(row);
    setDeleteOpUuid(generateOperationUuid());
    setDeleteError(null);
  };

  const openReceipt = (row?: LogicalLibraryRow) => {
    const targetSerial =
      row?._librarySerial ||
      selectedLibrarySerial ||
      availableFormTargets[0]?.librarySerial ||
      '';
    const targetNs =
      row?._namespace ||
      (targetSerial ? listByLibrary[targetSerial]?.namespace : '') ||
      (targetSerial === selectedLibrarySerial ? namespace ?? '' : '');
    setReceiptLibrarySerial(targetSerial);
    setReceiptNamespace(targetNs);
    setReceiptInitialId(row?.id);
    setReceiptInitialOp(row ? lastOperationById[row.id] : undefined);
    setReceiptOpen(true);
  };

  const handleConfirmDelete = async () => {
    if (!deleteTarget) {
      return;
    }
    setDeleting(true);
    setDeleteError(null);
    try {
      const action = buildDeleteLogicalLibraryAction(
        deleteTarget._librarySerial,
        deleteTarget._namespace,
        deleteTarget.id,
        deleteTarget.name,
        {
          revision: deleteTarget.revision,
          operation: deleteOpUuid,
        },
      );
      const outcome = await submitManagedMutation<LogicalLibraryChangeReceipt>(action);
      if (outcome.outcome === 'confirmed') {
        message.success(`逻辑带库「${deleteTarget.name}」已删除`);
        setLastOperationById((prev) => ({
          ...prev,
          [deleteTarget.id]: deleteOpUuid,
        }));
        if (detailRow?.id === deleteTarget.id) {
          setDetailOpen(false);
        }
        setDeleteTarget(null);
        void fetchLists();
      } else {
        setDeleteTarget(null);
      }
    } catch (err) {
      setDeleteError(formatUserFacingError(err));
      setDeleteTarget(null);
    } finally {
      setDeleting(false);
    }
  };

  const columns: ColumnsType<LogicalLibraryRow> = [
    {
      title: '逻辑库名',
      dataIndex: 'name',
      key: 'name',
      render: (name: string, record) => (
        <Button
          type="link"
          style={{ padding: 0, fontWeight: 500 }}
          onClick={() => {
            void openDetail(record);
          }}
        >
          {name}
        </Button>
      ),
    },
    {
      title: '物理库',
      key: 'physical_library',
      render: (_, record) => (
        <Space size={4} wrap>
          <span>{record._libraryName}</span>
          {record._libraryName !== record._librarySerial && (
            <Typography.Text type="secondary" style={{ fontSize: 12 }}>
              (<MonoText>{record._librarySerial}</MonoText>)
            </Typography.Text>
          )}
        </Space>
      ),
    },
    {
      title: '驱动器数',
      key: 'drives',
      render: (_, record) => (
        <Space size={4} wrap>
          <span>{record.resources.drives.length}</span>
          {record.resources.drives.slice(0, 3).map((d) => (
            <Tag key={d} color="geekblue">
              <MonoText>{d}</MonoText>
            </Tag>
          ))}
          {record.resources.drives.length > 3 && (
            <Tag>+{record.resources.drives.length - 3}</Tag>
          )}
        </Space>
      ),
    },
    {
      title: '存储槽数',
      key: 'storage_slots',
      width: 100,
      render: (_, record) => (
        <MonoText>{String(record.resources.storage_slots.length)}</MonoText>
      ),
    },
    {
      title: '普通池数',
      key: 'pool_count',
      width: 100,
      render: (_, record) => {
        const count = getLogicalLibraryPoolCount(record);
        return <MonoText>{count !== null ? String(count) : '—'}</MonoText>;
      },
    },
    {
      title: '资源冲突说明',
      key: 'conflict_summary',
      render: (_, record) => {
        const summary = extractConflictSummary(record);
        if (!summary) {
          return <StatusPill tone="ok">无冲突</StatusPill>;
        }
        return <StatusPill tone="warning">{summary}</StatusPill>;
      },
    },
    {
      title: '操作',
      key: 'actions',
      width: 240,
      render: (_, record) => {
        const poolCount = getLogicalLibraryPoolCount(record);
        const hasPools = poolCount !== null && poolCount > 0;
        return (
          <Space size={4} wrap>
            <Button
              size="small"
              type="link"
              onClick={() => {
                void openDetail(record);
              }}
            >
              详情
            </Button>
            <Button
              size="small"
              type="link"
              disabled={isReadOnly}
              onClick={() => openEdit(record)}
            >
              编辑
            </Button>
            <Button
              size="small"
              type="link"
              onClick={() => openReceipt(record)}
            >
              查询回执
            </Button>
            <Tooltip
              title={hasPools ? `存在 ${poolCount} 个下属普通池，删除前请先清空` : undefined}
            >
              <Button
                size="small"
                type="link"
                danger
                disabled={isReadOnly}
                onClick={() => openDelete(record)}
              >
                删除
              </Button>
            </Tooltip>
          </Space>
        );
      },
    },
  ];

  const canCreate =
    !isReadOnly && !isSinglePartitioningDisabled && availableFormTargets.length > 0;

  const headerInventoryState =
    !isAllLibraries && selectedLibrarySerial
      ? resolveInventoryState(singleListEntry?.data ?? null, activeLibrary)
      : null;

  const headerInventoryCollectedAt =
    !isAllLibraries && selectedLibrarySerial
      ? resolveInventoryCollectedAt(singleListEntry?.data ?? null, activeLibrary)
      : null;

  const totalPartitioningLibraries = libraries.filter(
    (lib) => lib.logical_partitioning_enabled !== false,
  ).length;
  const loadedLibraryCount = Object.keys(listByLibrary).length;

  return (
    <Space direction="vertical" size={16} style={{ width: '100%' }}>
      <PageHeaderBar
        title="逻辑带库"
        breadcrumbs={[{ title: '带库管理' }, { title: '逻辑带库' }]}
        subtitle="逻辑带库仅划分驱动器和存储槽位；同一物理带库内的所有逻辑带库共用共享进出口。"
        inventoryCollectedAt={headerInventoryCollectedAt}
        inventoryState={headerInventoryState}
        pageRefreshedAt={pageRefreshedAt}
        refreshing={loading}
        onRefresh={() => {
          void fetchLists();
        }}
        extra={
          <Button
            disabled={availableFormTargets.length === 0}
            onClick={() => openReceipt()}
          >
            查询回执
          </Button>
        }
        primaryAction={
          <Button
            type="primary"
            icon={<PlusOutlined />}
            disabled={!canCreate}
            onClick={openCreate}
          >
            新建逻辑带库
          </Button>
        }
      />

      {isSinglePartitioningDisabled && selectedLibrarySerial && (
        <Alert
          type="info"
          showIcon
          message="当前物理带库未启用逻辑划分"
          description={
            <Space direction="vertical" size={8}>
              <span>
                物理带库的逻辑划分由安装部署流程启用。未启用逻辑划分时，普通磁带池直接归属该物理带库管理。
              </span>
              <Button
                type="primary"
                size="small"
                onClick={() =>
                  navigateWithScope('/pools', { librarySerial: selectedLibrarySerial })
                }
              >
                前往该物理库的普通磁带池
              </Button>
            </Space>
          }
        />
      )}

      {isAllLibraries && failedLibraries.length > 0 && loadedLibraryCount > 0 && (
        <Alert
          type="warning"
          showIcon
          message={`已获取 ${loadedLibraryCount}/${totalPartitioningLibraries} 座带库，统计仅含已加载的带库`}
          description={`加载失败的物理带库：${failedLibraries.join('、')}`}
          action={
            <Button
              size="small"
              onClick={() => {
                void fetchLists();
              }}
            >
              重新加载
            </Button>
          }
        />
      )}

      {!isSinglePartitioningDisabled && (
        <Row gutter={[16, 16]}>
          <Col xs={24} sm={12} lg={6}>
            <Card style={{ borderColor: '#e0e7ef', borderRadius: 6 }} size="small">
              <Statistic title="逻辑带库数" value={allRows.length} />
              <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                范围：{selectedLibrary === ALL_LIBRARIES ? '全部物理带库' : selectedLibrary ?? '—'}
              </Typography.Text>
            </Card>
          </Col>
          <Col xs={24} sm={12} lg={6}>
            <Card style={{ borderColor: '#e0e7ef', borderRadius: 6 }} size="small">
              <Statistic
                title="未分配驱动器"
                value={unallocatedSummary.hasData ? unallocatedSummary.drives.length : '—'}
              />
              {unallocatedSummary.hasData ? (
                renderPreviewList(unallocatedSummary.drives, '暂无未分配驱动器')
              ) : (
                <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                  暂无可用库存数据
                </Typography.Text>
              )}
            </Card>
          </Col>
          <Col xs={24} sm={12} lg={6}>
            <Card style={{ borderColor: '#e0e7ef', borderRadius: 6 }} size="small">
              <Statistic
                title="未分配存储槽"
                value={unallocatedSummary.hasData ? unallocatedSummary.storageSlots.length : '—'}
              />
              {unallocatedSummary.hasData ? (
                renderPreviewList(unallocatedSummary.storageSlots, '暂无未分配存储槽')
              ) : (
                <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                  暂无可用库存数据
                </Typography.Text>
              )}
            </Card>
          </Col>
          <Col xs={24} sm={12} lg={6}>
            <Card style={{ borderColor: '#e0e7ef', borderRadius: 6 }} size="small">
              <Typography.Text strong style={{ display: 'block', marginBottom: 4 }}>
                共享进出口
              </Typography.Text>
              <Typography.Text type="secondary" style={{ fontSize: 12, display: 'block' }}>
                进出口由本物理带库内的所有逻辑带库共用，无需分配。
              </Typography.Text>
              {selectedLibrarySerial && (
                <Button
                  type="link"
                  size="small"
                  style={{ padding: 0, marginTop: 6, height: 'auto' }}
                  onClick={() =>
                    openSharedIeDrawer(selectedLibrarySerial, {
                      label: '返回逻辑带库',
                      source: 'logical-libraries-list',
                    })
                  }
                >
                  查看共享进出口
                </Button>
              )}
            </Card>
          </Col>
        </Row>
      )}

      {loadError && (
        <Alert
          type="error"
          showIcon
          message="加载逻辑带库列表失败"
          description={loadError}
          closable
          onClose={() => setLoadError(null)}
        />
      )}

      {deleteError && (
        <Alert
          type="error"
          showIcon
          message="无法删除逻辑带库"
          description={deleteError}
          closable
          onClose={() => setDeleteError(null)}
        />
      )}

      <Card
        style={{ borderColor: '#e0e7ef', borderRadius: 6 }}
        title="逻辑带库列表"
        extra={
          <Space wrap>
            <Input
              allowClear
              prefix={<SearchOutlined />}
              placeholder="搜索逻辑库名、物理库或 ID"
              value={searchText}
              onChange={(e) => setSearchText(e.target.value)}
              style={{ width: 240 }}
            />
          </Space>
        }
      >
        <Table<LogicalLibraryRow>
          rowKey={(row) => `${row._librarySerial}:${row.id}`}
          columns={columns}
          dataSource={filteredRows}
          loading={loading || contextLoading}
          pagination={{ pageSize: 20, showSizeChanger: false }}
          locale={{
            emptyText: isSinglePartitioningDisabled
              ? '当前物理带库未启用逻辑划分'
              : '暂无逻辑带库记录',
          }}
        />
      </Card>

      {detailRow && (
        <LogicalLibraryDetailDrawer
          open={detailOpen}
          librarySerial={detailRow._librarySerial}
          libraryDisplayName={detailRow._libraryName}
          record={detailRow}
          detail={detailData}
          unallocatedResources={
            listByLibrary[detailRow._librarySerial]?.data.unallocated_resources ?? null
          }
          loading={detailLoading}
          error={detailError}
          isReadOnly={isReadOnly}
          onClose={() => setDetailOpen(false)}
          onEdit={() => {
            setDetailOpen(false);
            openEdit(detailRow);
          }}
          onDelete={() => openDelete(detailRow)}
          onLookupReceipt={() => openReceipt(detailRow)}
        />
      )}

      <LogicalLibraryFormDrawer
        open={formOpen}
        mode={formMode}
        availableTargets={availableFormTargets}
        initialLibrarySerial={
          formMode === 'edit' ? editingRow?._librarySerial ?? null : selectedLibrarySerial
        }
        editingRecord={editingRow}
        onClose={() => setFormOpen(false)}
        onSuccess={(info) => {
          if (info) {
            setLastOperationById((prev) => ({
              ...prev,
              [info.logicalLibraryId]: info.operation,
            }));
          }
          void fetchLists();
        }}
        onConflictRefresh={(serial) => {
          void refreshLibraryBySerial(serial);
        }}
      />

      {receiptLibrarySerial && receiptNamespace && (
        <LogicalLibraryReceiptDrawer
          open={receiptOpen}
          librarySerial={receiptLibrarySerial}
          namespace={receiptNamespace}
          logicalLibraries={listByLibrary[receiptLibrarySerial]?.data.items ?? []}
          initialLogicalLibraryId={receiptInitialId}
          initialOperation={receiptInitialOp}
          onClose={() => setReceiptOpen(false)}
        />
      )}

      <DestructiveConfirmModal
        open={Boolean(deleteTarget)}
        title="删除逻辑带库"
        actionLabel="删除逻辑带库"
        librarySerial={deleteTarget?._librarySerial ?? ''}
        targetLabel={deleteTarget ? `${deleteTarget.name} (${deleteTarget.id})` : ''}
        impactSummary="删除前请确认该逻辑带库下无下属普通磁带池。删除后将释放其驱动器和存储槽位划分，不影响本物理带库的共享进出口槽位。"
        requireTypedTarget={deleteTarget?.name}
        loading={deleting}
        onCancel={() => {
          if (!deleting) {
            setDeleteTarget(null);
          }
        }}
        onConfirm={handleConfirmDelete}
      />
    </Space>
  );
};

export default LogicalLibrariesPage;
