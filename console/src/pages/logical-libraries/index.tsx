import React, { useCallback, useEffect, useMemo, useState } from 'react';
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
  Typography,
  message,
} from 'antd';
import type { ColumnsType } from 'antd/es/table';
import {
  PlusOutlined,
  ReloadOutlined,
  SearchOutlined,
} from '@ant-design/icons';
import { DestructiveConfirmModal } from '@/components/DestructiveConfirmModal';
import { MonoText } from '@/components/MonoText';
import { useLibraryContext } from '@/context/LibraryContext';
import { useTaskTracker } from '@/context/TaskTrackerContext';
import { ApiError } from '@/services/http';
import {
  buildDeleteLogicalLibraryAction,
  getLogicalLibrary,
  listLogicalLibraries,
} from '@/services/logicalLibrariesApi';
import type {
  LogicalLibraryChangeReceipt,
  LogicalLibraryDetailResponse,
  LogicalLibraryListResponse,
  LogicalLibraryRecord,
} from '@/services/logicalLibrariesApi';
import { generateOperationUuid } from '@/services/tasksApi';
import { LogicalLibraryDetailDrawer } from './LogicalLibraryDetailDrawer';
import { LogicalLibraryFormDrawer } from './LogicalLibraryFormDrawer';
import { LogicalLibraryReceiptDrawer } from './LogicalLibraryReceiptDrawer';

function formatApiError(err: unknown): string {
  if (err instanceof ApiError) {
    if (err.detail && err.detail !== err.error) {
      return `${err.error}：${err.detail}`;
    }
    return err.error || err.rawBody || `HTTP ${err.status}`;
  }
  return err instanceof Error ? err.message : String(err);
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
  const { selectedLibrary, namespace, contextLoading, isReadOnly } = useLibraryContext();
  const { submitManagedMutation } = useTaskTracker();

  const [listData, setListData] = useState<LogicalLibraryListResponse | null>(null);
  const [loading, setLoading] = useState(false);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [searchText, setSearchText] = useState('');

  // Detail drawer state
  const [detailOpen, setDetailOpen] = useState(false);
  const [detailRecord, setDetailRecord] = useState<LogicalLibraryRecord | null>(null);
  const [detailData, setDetailData] = useState<LogicalLibraryDetailResponse | null>(null);
  const [detailLoading, setDetailLoading] = useState(false);
  const [detailError, setDetailError] = useState<string | null>(null);

  // Create / Edit drawer state
  const [formOpen, setFormOpen] = useState(false);
  const [formMode, setFormMode] = useState<'create' | 'edit'>('create');
  const [editingRecord, setEditingRecord] = useState<LogicalLibraryRecord | null>(null);

  // Delete confirm modal state
  const [deleteTarget, setDeleteTarget] = useState<LogicalLibraryRecord | null>(null);
  const [deleteOpUuid, setDeleteOpUuid] = useState<string>('');
  const [deleting, setDeleting] = useState(false);
  const [deleteError, setDeleteError] = useState<string | null>(null);

  // Receipt lookup drawer state
  const [receiptOpen, setReceiptOpen] = useState(false);
  const [receiptInitialId, setReceiptInitialId] = useState<string | undefined>(undefined);
  const [receiptInitialOp, setReceiptInitialOp] = useState<string | undefined>(undefined);
  const [lastOperationById, setLastOperationById] = useState<Record<string, string>>({});

  const fetchList = useCallback(
    async (signal?: AbortSignal) => {
      if (!selectedLibrary || !namespace) {
        setListData(null);
        return;
      }
      setLoading(true);
      setLoadError(null);
      try {
        const res = await listLogicalLibraries(selectedLibrary, namespace, signal);
        setListData(res);
      } catch (err) {
        if (signal?.aborted) {
          return;
        }
        setLoadError(formatApiError(err));
      } finally {
        if (!signal?.aborted) {
          setLoading(false);
        }
      }
    },
    [selectedLibrary, namespace],
  );

  useEffect(() => {
    const controller = new AbortController();
    void fetchList(controller.signal);
    return () => {
      controller.abort();
    };
  }, [fetchList]);

  const openDetail = useCallback(
    async (record: LogicalLibraryRecord) => {
      if (!selectedLibrary || !namespace) {
        return;
      }
      setDetailRecord(record);
      setDetailData(null);
      setDetailError(null);
      setDetailOpen(true);
      setDetailLoading(true);
      try {
        const res = await getLogicalLibrary(selectedLibrary, namespace, record.id);
        setDetailData(res);
      } catch (err) {
        setDetailError(formatApiError(err));
      } finally {
        setDetailLoading(false);
      }
    },
    [selectedLibrary, namespace],
  );

  const openCreate = () => {
    setFormMode('create');
    setEditingRecord(null);
    setFormOpen(true);
  };

  const openEdit = (record: LogicalLibraryRecord) => {
    setFormMode('edit');
    setEditingRecord(record);
    setFormOpen(true);
  };

  const openDelete = (record: LogicalLibraryRecord) => {
    setDeleteTarget(record);
    setDeleteOpUuid(generateOperationUuid());
    setDeleteError(null);
  };

  const openReceipt = (record?: LogicalLibraryRecord) => {
    setReceiptInitialId(record?.id);
    setReceiptInitialOp(record ? lastOperationById[record.id] : undefined);
    setReceiptOpen(true);
  };

  const handleConfirmDelete = async () => {
    if (!selectedLibrary || !namespace || !deleteTarget) {
      return;
    }
    setDeleting(true);
    setDeleteError(null);
    try {
      const action = buildDeleteLogicalLibraryAction(
        selectedLibrary,
        namespace,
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
        if (detailRecord?.id === deleteTarget.id) {
          setDetailOpen(false);
        }
        setDeleteTarget(null);
        void fetchList();
      } else {
        setDeleteTarget(null);
      }
    } catch (err) {
      setDeleteError(formatApiError(err));
      setDeleteTarget(null);
    } finally {
      setDeleting(false);
    }
  };

  const items = listData?.items ?? [];
  const unallocated = listData?.unallocated_resources ?? null;

  const filteredItems = useMemo(() => {
    const q = searchText.trim().toLowerCase();
    if (!q) {
      return items;
    }
    return items.filter(
      (item) => item.name.toLowerCase().includes(q) || item.id.toLowerCase().includes(q),
    );
  }, [items, searchText]);

  const columns: ColumnsType<LogicalLibraryRecord> = [
    {
      title: '逻辑带库名称',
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
      title: '逻辑带库 ID',
      dataIndex: 'id',
      key: 'id',
      render: (id: string) => <MonoText copyable>{id}</MonoText>,
    },
    {
      title: '修订号',
      dataIndex: 'revision',
      key: 'revision',
      width: 90,
      render: (rev: number) => (
        <Tag color="blue">
          <MonoText>{String(rev)}</MonoText>
        </Tag>
      ),
    },
    {
      title: '驱动器',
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
      title: '存储槽',
      key: 'storage_slots',
      width: 90,
      render: (_, record) => <MonoText>{String(record.resources.storage_slots.length)}</MonoText>,
    },
    {
      title: 'I/E 槽',
      key: 'ie_slots',
      width: 90,
      render: (_, record) => <MonoText>{String(record.resources.ie_slots.length)}</MonoText>,
    },
    {
      title: '操作',
      key: 'actions',
      width: 240,
      render: (_, record) => (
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
          <Button
            size="small"
            type="link"
            danger
            disabled={isReadOnly}
            onClick={() => openDelete(record)}
          >
            删除
          </Button>
        </Space>
      ),
    },
  ];

  const canOperate = Boolean(selectedLibrary && namespace);

  return (
    <Space direction="vertical" size={16} style={{ width: '100%' }}>
      <Row gutter={[16, 16]}>
        <Col xs={24} sm={12} lg={6}>
          <Card style={{ borderColor: '#e0e7ef', borderRadius: 6 }} size="small">
            <Statistic title="逻辑带库总数" value={items.length} />
            <Typography.Text type="secondary" style={{ fontSize: 12 }}>
              物理带库：<MonoText>{selectedLibrary ?? '-'}</MonoText>
            </Typography.Text>
          </Card>
        </Col>
        <Col xs={24} sm={12} lg={6}>
          <Card style={{ borderColor: '#e0e7ef', borderRadius: 6 }} size="small">
            <Statistic
              title="未分配驱动器"
              value={unallocated ? unallocated.drives.length : '-'}
            />
            {unallocated ? (
              renderPreviewList(unallocated.drives, '暂无空闲驱动器')
            ) : (
              <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                当前无可用库存观测
              </Typography.Text>
            )}
          </Card>
        </Col>
        <Col xs={24} sm={12} lg={6}>
          <Card style={{ borderColor: '#e0e7ef', borderRadius: 6 }} size="small">
            <Statistic
              title="未分配存储槽"
              value={unallocated ? unallocated.storage_slots.length : '-'}
            />
            {unallocated ? (
              renderPreviewList(unallocated.storage_slots, '暂无空闲存储槽')
            ) : (
              <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                当前无可用库存观测
              </Typography.Text>
            )}
          </Card>
        </Col>
        <Col xs={24} sm={12} lg={6}>
          <Card style={{ borderColor: '#e0e7ef', borderRadius: 6 }} size="small">
            <Statistic
              title="未分配 I/E 槽"
              value={unallocated ? unallocated.ie_slots.length : '-'}
            />
            {unallocated ? (
              renderPreviewList(unallocated.ie_slots, '暂无空闲 I/E 槽')
            ) : (
              <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                当前无可用库存观测
              </Typography.Text>
            )}
          </Card>
        </Col>
      </Row>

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
          message="删除逻辑带库失败"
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
              placeholder="搜索名称或 UUID"
              value={searchText}
              onChange={(e) => setSearchText(e.target.value)}
              style={{ width: 220 }}
            />
            <Button disabled={!canOperate} onClick={() => openReceipt()}>
              查询变更/激活回执
            </Button>
            <Button
              icon={<ReloadOutlined />}
              loading={loading}
              disabled={!canOperate}
              onClick={() => {
                void fetchList();
              }}
            >
              刷新
            </Button>
            <Button
              type="primary"
              icon={<PlusOutlined />}
              disabled={!canOperate || isReadOnly}
              onClick={openCreate}
            >
              新建逻辑带库
            </Button>
          </Space>
        }
      >
        <Table<LogicalLibraryRecord>
          rowKey="id"
          columns={columns}
          dataSource={filteredItems}
          loading={loading || contextLoading}
          pagination={{ pageSize: 20, showSizeChanger: false }}
          locale={{ emptyText: canOperate ? '当前物理带库尚未划分逻辑带库' : '请先选择物理带库' }}
        />
      </Card>

      {selectedLibrary && namespace && (
        <>
          <LogicalLibraryDetailDrawer
            open={detailOpen}
            librarySerial={selectedLibrary}
            namespace={namespace}
            record={detailRecord}
            detail={detailData}
            loading={detailLoading}
            error={detailError}
            isReadOnly={isReadOnly}
            onClose={() => setDetailOpen(false)}
            onEdit={(rec) => {
              setDetailOpen(false);
              openEdit(rec);
            }}
            onDelete={(rec) => openDelete(rec)}
            onLookupReceipt={(rec) => openReceipt(rec)}
          />

          <LogicalLibraryFormDrawer
            open={formOpen}
            mode={formMode}
            librarySerial={selectedLibrary}
            namespace={namespace}
            editingRecord={editingRecord}
            unallocatedResources={unallocated}
            onClose={() => setFormOpen(false)}
            onSuccess={(info) => {
              if (info) {
                setLastOperationById((prev) => ({
                  ...prev,
                  [info.logicalLibraryId]: info.operation,
                }));
              }
              void fetchList();
            }}
          />

          <LogicalLibraryReceiptDrawer
            open={receiptOpen}
            librarySerial={selectedLibrary}
            namespace={namespace}
            logicalLibraries={items}
            initialLogicalLibraryId={receiptInitialId}
            initialOperation={receiptInitialOp}
            onClose={() => setReceiptOpen(false)}
          />
        </>
      )}

      <DestructiveConfirmModal
        open={Boolean(deleteTarget)}
        title="确认删除逻辑带库"
        actionLabel="删除逻辑带库"
        librarySerial={selectedLibrary ?? '-'}
        targetLabel={deleteTarget ? `${deleteTarget.name} (${deleteTarget.id})` : '-'}
        requireTypedTarget={deleteTarget?.name}
        impactSummary="删除无引用的逻辑带库后，其已分配的物理驱动器、存储槽与 I/E 槽将释放回物理带库未分配资源池。若该逻辑带库仍被存储池引用或修订号已变化，后端将拒绝本次删除。此操作不可撤销。"
        loading={deleting}
        onConfirm={handleConfirmDelete}
        onCancel={() => {
          if (!deleting) {
            setDeleteTarget(null);
          }
        }}
      />
    </Space>
  );
};

export default LogicalLibrariesPage;
