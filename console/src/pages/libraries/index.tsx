import React, { useCallback, useEffect, useState } from 'react';
import {
  Alert,
  Button,
  Card,
  Descriptions,
  Divider,
  Drawer,
  Form,
  Input,
  Space,
  Spin,
  Table,
  Tag,
  Tooltip,
  Typography,
} from 'antd';
import type { ColumnsType } from 'antd/es/table';
import {
  ExportOutlined,
  EyeOutlined,
  ImportOutlined,
  ReloadOutlined,
  SearchOutlined,
  SyncOutlined,
} from '@ant-design/icons';
import { DestructiveConfirmModal } from '@/components/DestructiveConfirmModal';
import { MonoText } from '@/components/MonoText';
import { StatusPill } from '@/components/StatusPill';
import type { StatusPillTone } from '@/components/StatusPill';
import { useLibraryContext } from '@/context/LibraryContext';
import { useTaskTracker } from '@/context/TaskTrackerContext';
import { fetchLibraryContext } from '@/services/api';
import { ApiError } from '@/services/http';
import {
  buildRescanRequest,
  getLibraryDetail,
  getLibraryHandoff,
  handoffPath,
  rescanLibraryPath,
} from '@/services/librariesApi';
import type {
  LibraryDetailResponse,
  LibraryHandoff,
  LibraryHandoffPhase,
} from '@/services/librariesApi';
import { generateOperationUuid } from '@/services/tasksApi';
import type { ManagementTask } from '@/services/tasksApi';
import type { LibraryContextResponse, LibrarySummary } from '@/services/types';

function formatBackendError(err: unknown): string {
  if (err instanceof ApiError) {
    if (err.detail && err.detail !== err.error) {
      return `[HTTP ${err.status}] ${err.error}：${err.detail}`;
    }
    return err.status > 0 ? `[HTTP ${err.status}] ${err.error}` : err.error;
  }
  return err instanceof Error ? err.message : String(err);
}

function handoffPhaseMeta(phase: LibraryHandoffPhase): { tone: StatusPillTone; label: string } {
  switch (phase) {
    case 'online':
      return { tone: 'ok', label: '在线 (online)' };
    case 'releasing':
      return { tone: 'warning', label: '交还中 (releasing)' };
    case 'released':
      return { tone: 'neutral', label: '已交还 (released)' };
    case 'loading':
      return { tone: 'warning', label: '接管中 (loading)' };
    case 'blocked':
      return { tone: 'error', label: '已阻塞 (blocked)' };
    case 'failed':
      return { tone: 'error', label: '失败 (failed)' };
    default:
      return { tone: 'neutral', label: String(phase) };
  }
}

const LibrariesPage: React.FC = () => {
  const {
    cluster,
    libraries,
    selectedLibrary,
    libraryContext,
    namespace: activeNamespace,
    epoch: activeEpoch,
    isReadOnly,
    loading,
    refreshAll,
  } = useLibraryContext();
  const { submitManagedMutation, subscribeTaskTerminal } = useTaskTracker();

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
  const [detailData, setDetailData] = useState<LibraryDetailResponse | null>(null);
  const [detailContext, setDetailContext] = useState<LibraryContextResponse | null>(null);
  const [detailLoading, setDetailLoading] = useState(false);
  const [detailError, setDetailError] = useState<string | null>(null);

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
  const [lookupOperation, setLookupOperation] = useState('');
  const [lookupResult, setLookupResult] = useState<LibraryHandoff | null>(null);
  const [lookupLoading, setLookupLoading] = useState(false);
  const [lookupError, setLookupError] = useState<string | null>(null);

  const resolveLibraryContext = useCallback(
    async (record: LibrarySummary): Promise<{ namespace: string; epoch: number }> => {
      if (
        record.library_serial === selectedLibrary &&
        activeNamespace &&
        activeEpoch !== null
      ) {
        return { namespace: activeNamespace, epoch: activeEpoch };
      }
      const cached = contextCache[record.library_serial];
      if (cached) {
        return { namespace: cached.namespace, epoch: cached.window.accepting };
      }
      const fetched = await fetchLibraryContext(record.library_serial);
      setContextCache((prev) => ({ ...prev, [record.library_serial]: fetched }));
      return { namespace: fetched.namespace, epoch: fetched.window.accepting };
    },
    [activeEpoch, activeNamespace, contextCache, selectedLibrary],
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
    async (record: LibrarySummary) => {
      setDetailSerial(record.library_serial);
      setDetailData(null);
      setDetailError(null);
      setDetailLoading(true);
      try {
        const ctx =
          record.library_serial === selectedLibrary && libraryContext
            ? libraryContext
            : await fetchLibraryContext(record.library_serial);
        setDetailContext(ctx);
        setContextCache((prev) => ({ ...prev, [record.library_serial]: ctx }));

        const detail = await getLibraryDetail(record.library_serial, ctx.namespace);
        setDetailData(detail);
        if (detail.library.handoff) {
          recordHandoffReceipt(detail.library.handoff);
        }
      } catch (err) {
        setDetailError(formatBackendError(err));
      } finally {
        setDetailLoading(false);
      }
    },
    [libraryContext, recordHandoffReceipt, selectedLibrary],
  );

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
          summary: `物理带库库存重扫 (${record.library_serial})`,
          method: 'POST',
          path: rescanLibraryPath(record.library_serial),
          statusPath: `/libraries/${encodeURIComponent(record.library_serial)}/admin/tasks/${epoch}/${encodeURIComponent(operation)}`,
          body: request,
        });

        if (outcome.outcome === 'confirmed') {
          setPageNotice({
            type: 'info',
            message: `已提交库存重扫任务（${record.library_serial}）`,
            description: `操作 ID：${outcome.data.operation}，当前状态：${outcome.data.status}`,
          });
        } else {
          setPageNotice({
            type: 'warning',
            message: `库存重扫请求结果未知，已记录为待核对意图（${record.library_serial}）`,
            description: `原操作 ID：${outcome.intent.operation}。请前往「管理任务」页核对状态或按原 ID 重试。`,
          });
        }
      } catch (err) {
        setPageError(formatBackendError(err));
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
        summary: `带库交还 Release (${target.library_serial})`,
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
          message: `带库交还（Release）结果未知，已保留为待核对意图（${target.library_serial}）`,
          description: `原操作 ID：${outcome.intent.operation}。刷新后仍可凭此操作 ID 查询交还状态或幂等重试。`,
        });
      }
    } catch (err) {
      setReleaseTarget(null);
      setPageError(formatBackendError(err));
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
      setAcquireError('请输入原交还回执 UUID（release）');
      return;
    }
    const target = acquireTarget;
    setAcquireError(null);
    setPageError(null);
    setPageNotice(null);
    setAcquireSubmitting(true);
    try {
      const namespace = await resolveNamespace(target);
      const operation = generateOperationUuid();
      const path = handoffPath(target.library_serial, operation);
      const outcome = await submitManagedMutation<LibraryHandoff>({
        operation,
        librarySerial: target.library_serial,
        namespace,
        kind: 'library-handoff-acquire',
        summary: `带库接管 Acquire (${target.library_serial})`,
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
          message: `带库接管（Acquire）结果未知，已保留为待核对意图（${target.library_serial}）`,
          description: `原操作 ID：${outcome.intent.operation}。刷新后仍可凭此操作 ID 查询接管状态或幂等重试。`,
        });
      }
    } catch (err) {
      const formatted = formatBackendError(err);
      setAcquireError(formatted);
      setPageError(formatted);
    } finally {
      setAcquireSubmitting(false);
    }
  }, [
    acquireReleaseUuid,
    acquireTarget,
    recordHandoffReceipt,
    resolveNamespace,
    submitManagedMutation,
  ]);

  const openStatusDrawer = useCallback(
    (record: LibrarySummary) => {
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
      setLookupError('请输入要查询的带库交还操作 UUID');
      return;
    }
    setLookupLoading(true);
    setLookupError(null);
    try {
      const namespace = await resolveNamespace(statusTarget);
      const receipt = await getLibraryHandoff(statusTarget.library_serial, namespace, op);
      recordHandoffReceipt(receipt);
      setLookupResult(receipt);
    } catch (err) {
      setLookupResult(null);
      setLookupError(formatBackendError(err));
    } finally {
      setLookupLoading(false);
    }
  }, [lookupOperation, recordHandoffReceipt, resolveNamespace, statusTarget]);

  const columns: ColumnsType<LibrarySummary> = [
    {
      title: '物理带库序列号',
      dataIndex: 'library_serial',
      key: 'library_serial',
      render: (serial: string) => (
        <Space size={6}>
          <MonoText copyable>{serial}</MonoText>
          {cluster?.default_library === serial && <Tag color="blue">默认</Tag>}
          {selectedLibrary === serial && <Tag color="geekblue">当前</Tag>}
        </Space>
      ),
    },
    {
      title: '型号',
      dataIndex: 'model',
      key: 'model',
      render: (model?: string) => model || '-',
    },
    {
      title: '驱动器数',
      dataIndex: 'num_of_drives',
      key: 'num_of_drives',
      render: (count?: number, record?: LibrarySummary) => (
        <span>
          <MonoText>{count ?? 0}</MonoText>
          {record?.num_of_volumes !== undefined ? (
            <Typography.Text type="secondary" style={{ marginLeft: 8 }}>
              ({record.num_of_volumes} 磁带)
            </Typography.Text>
          ) : null}
        </span>
      ),
    },
    {
      title: '活动目录命名空间',
      dataIndex: 'namespace',
      key: 'namespace',
      render: (ns?: string | null) =>
        ns ? (
          <Tooltip title={ns}>
            <MonoText>{ns.length > 18 ? `${ns.slice(0, 8)}...${ns.slice(-6)}` : ns}</MonoText>
          </Tooltip>
        ) : (
          '-'
        ),
    },
    {
      title: '交还状态',
      key: 'handoff_status',
      render: (_, record) => {
        const known = handoffByLibrary[record.library_serial];
        if (known) {
          const meta = handoffPhaseMeta(known.phase);
          return <StatusPill tone={meta.tone}>{meta.label}</StatusPill>;
        }
        if (record.executor_ready === true) {
          return <StatusPill tone="ok">在线 (online)</StatusPill>;
        }
        if (record.executor_ready === false) {
          return <StatusPill tone="warning">未就绪</StatusPill>;
        }
        return <StatusPill tone="neutral">{record.execution_readiness || '未知'}</StatusPill>;
      },
    },
    {
      title: '操作',
      key: 'actions',
      render: (_, record) => (
        <Space size={4} wrap onClick={(e) => e.stopPropagation()}>
          <Button
            size="small"
            type="link"
            icon={<EyeOutlined />}
            onClick={() => void loadDetail(record)}
          >
            详情
          </Button>
          <Button
            size="small"
            type="link"
            icon={<SyncOutlined />}
            disabled={isReadOnly}
            loading={rescanLoadingSerial === record.library_serial}
            onClick={() => void handleRescan(record)}
          >
            重扫
          </Button>
          <Button
            size="small"
            type="link"
            danger
            icon={<ExportOutlined />}
            disabled={isReadOnly}
            onClick={() => {
              setPageError(null);
              setReleaseTarget(record);
            }}
          >
            交还
          </Button>
          <Button
            size="small"
            type="link"
            icon={<ImportOutlined />}
            disabled={isReadOnly}
            onClick={() => openAcquireDrawer(record)}
          >
            接管
          </Button>
          <Button
            size="small"
            type="link"
            icon={<SearchOutlined />}
            onClick={() => openStatusDrawer(record)}
          >
            查询交还状态
          </Button>
        </Space>
      ),
    },
  ];

  const activeDetailHandoff = detailSerial
    ? detailData?.library.handoff ?? handoffByLibrary[detailSerial] ?? null
    : null;
  const activeDetailRecord = detailSerial
    ? libraries.find((item) => item.library_serial === detailSerial) ?? null
    : null;

  return (
    <Space direction="vertical" size={16} style={{ width: '100%' }}>
      <div
        style={{
          display: 'flex',
          alignItems: 'center',
          justifyContent: 'space-between',
        }}
      >
        <div>
          <Typography.Title level={4} style={{ margin: 0 }}>
            物理带库
          </Typography.Title>
          <Typography.Text type="secondary">
            查看物理带库库存与管理代次，触发库存重扫（Rescan）以及执行带库交还（Release / Acquire）
          </Typography.Text>
        </div>
        <Button icon={<ReloadOutlined />} loading={loading} onClick={() => void refreshAll()}>
          刷新
        </Button>
      </div>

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
          dataSource={libraries}
          pagination={false}
          size="middle"
          locale={{ emptyText: '暂无已配置的物理带库' }}
          onRow={(record) => ({
            onClick: () => void loadDetail(record),
            style: { cursor: 'pointer' },
          })}
        />
      </Card>

      {/* Detail Drawer */}
      <Drawer
        title={
          detailSerial ? (
            <Space>
              <span>物理带库详情</span>
              <MonoText>{detailSerial}</MonoText>
            </Space>
          ) : (
            '物理带库详情'
          )
        }
        width={620}
        open={detailSerial !== null}
        destroyOnClose
        onClose={() => setDetailSerial(null)}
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
                重扫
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
        ) : detailData ? (
          <Space direction="vertical" size={16} style={{ width: '100%' }}>
            <Descriptions title="基本信息与上下文" bordered size="small" column={1}>
              <Descriptions.Item label="物理带库序列号">
                <MonoText copyable>{detailData.library_serial}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="活动目录命名空间">
                <MonoText copyable>{detailData.namespace}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="当前管理代次 (accepting)">
                <MonoText>{detailContext?.window?.accepting ?? '-'}</MonoText>
                {detailContext?.window?.first_retained !== undefined && (
                  <Typography.Text type="secondary" style={{ marginLeft: 8 }}>
                    (最早保留代次: {detailContext.window.first_retained})
                  </Typography.Text>
                )}
              </Descriptions.Item>
              <Descriptions.Item label="所有权代次 (owner_epoch)">
                <MonoText>{detailData.library.owner_epoch ?? '-'}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="型号 / 厂商">
                {detailData.library.model || '-'}{' '}
                {detailData.library.scsi_vendor_id ? `(${detailData.library.scsi_vendor_id})` : ''}
              </Descriptions.Item>
              <Descriptions.Item label="固件版本">
                <MonoText>{detailData.library.scsi_firmware_revision ?? '-'}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="活动节点 / 驱动器级 HA">
                {detailData.library.active_node !== null &&
                detailData.library.active_node !== undefined
                  ? `Node ${detailData.library.active_node}`
                  : '-'}{' '}
                /{' '}
                {detailData.library.drive_level_ha ? (
                  <StatusPill tone="ok">已启用</StatusPill>
                ) : (
                  <StatusPill tone="neutral">未启用</StatusPill>
                )}
              </Descriptions.Item>
            </Descriptions>

            <Descriptions title="物理库存汇总" bordered size="small" column={2}>
              <Descriptions.Item label="驱动器数">
                <MonoText>{detailData.library.num_of_drives ?? 0}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="磁带数">
                <MonoText>{detailData.library.num_of_volumes ?? 0}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="存储槽数">
                <MonoText>{detailData.library.num_of_slots ?? '-'}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="I/E 槽数">
                <MonoText>{detailData.library.num_of_ieslots ?? '-'}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="驱动器序列号" span={2}>
                {detailData.library.drive_serials && detailData.library.drive_serials.length > 0 ? (
                  <Space wrap size={4}>
                    {detailData.library.drive_serials.map((drv) => (
                      <Tag key={drv}>
                        <MonoText>{drv}</MonoText>
                      </Tag>
                    ))}
                  </Space>
                ) : (
                  '-'
                )}
              </Descriptions.Item>
              <Descriptions.Item label="最近库存观测时间" span={2}>
                <MonoText>
                  {detailData.library.inventory?.observed_at ??
                    detailData.library.inventory_observation?.observed_at ??
                    '-'}
                </MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="观测节点 / 轮次" span={2}>
                Node {detailData.library.inventory?.owner ?? '-'} / Round{' '}
                {detailData.library.inventory?.round ?? '-'}
              </Descriptions.Item>
            </Descriptions>

            <div>
              <Typography.Title level={5} style={{ marginTop: 0 }}>
                带库交还状态与回执
              </Typography.Title>
              {activeDetailHandoff ? (
                <Descriptions bordered size="small" column={1}>
                  <Descriptions.Item label="当前阶段">
                    <StatusPill tone={handoffPhaseMeta(activeDetailHandoff.phase).tone}>
                      {handoffPhaseMeta(activeDetailHandoff.phase).label}
                    </StatusPill>
                  </Descriptions.Item>
                  <Descriptions.Item label="操作 UUID">
                    <MonoText copyable>{activeDetailHandoff.operation}</MonoText>
                  </Descriptions.Item>
                  {activeDetailHandoff.release && (
                    <Descriptions.Item label="关联交还回执 UUID">
                      <MonoText copyable>{activeDetailHandoff.release}</MonoText>
                    </Descriptions.Item>
                  )}
                  <Descriptions.Item label="详情">
                    {activeDetailHandoff.detail || '-'}
                  </Descriptions.Item>
                </Descriptions>
              ) : (
                <Typography.Text type="secondary">
                  当前无进行中的带库交还回执；可点击下方入口发起交还或按操作 UUID 查询历史回执。
                </Typography.Text>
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
                    发起带库交还 (Release)
                  </Button>
                  <Button
                    size="small"
                    icon={<ImportOutlined />}
                    disabled={isReadOnly}
                    onClick={() => openAcquireDrawer(activeDetailRecord)}
                  >
                    发起带库接管 (Acquire)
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
        ) : null}
      </Drawer>

      {/* High-risk Release Confirmation Modal */}
      <DestructiveConfirmModal
        open={releaseTarget !== null}
        title="确认发起带库交还（Release）"
        actionLabel="带库交还（Release）"
        librarySerial={releaseTarget?.library_serial ?? ''}
        targetLabel={releaseTarget?.library_serial ?? ''}
        requireTypedTarget={releaseTarget?.library_serial}
        impactSummary="发起带库交还将把整座物理带库的控制权临时移交给外部应用，期间 Tape Vault 将暂停该带库的驱动器与机械手调度。请确认无进行中的业务读写后继续。"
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
              <span>发起带库接管（Acquire）</span>
              <MonoText>{acquireTarget.library_serial}</MonoText>
            </Space>
          ) : (
            '发起带库接管（Acquire）'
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
            <Button
              disabled={acquireSubmitting}
              onClick={() => setAcquireTarget(null)}
            >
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
            description="带库接管需要提供原 Release 操作返回的回执 UUID。提交后将通过固定操作 UUID 执行幂等接管，断网或超时时会自动保存为待核对意图。"
          />

          {acquireError && (
            <Alert type="error" showIcon message="接管请求失败" description={acquireError} />
          )}

          <Form layout="vertical">
            <Form.Item label="目标物理带库">
              <MonoText>{acquireTarget?.library_serial ?? '-'}</MonoText>
            </Form.Item>
            <Form.Item
              label="原交还回执 UUID (release)"
              htmlFor="acquire-release-uuid"
              required
              extra="若当前会话已执行过 Release，将自动带入该回执 UUID，也可手动编辑。"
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
        onClose={() => setStatusTarget(null)}
      >
        <Space direction="vertical" size={16} style={{ width: '100%' }}>
          <Form layout="vertical">
            <Form.Item label="交还操作 UUID" htmlFor="handoff-lookup-operation">
              <Space.Compact style={{ width: '100%' }}>
                <Input
                  id="handoff-lookup-operation"
                  value={lookupOperation}
                  onChange={(e) => setLookupOperation(e.target.value)}
                  placeholder="输入 Release 或 Acquire 的操作 UUID"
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
                <Descriptions.Item label="目录命名空间">
                  <MonoText copyable>{lookupResult.namespace}</MonoText>
                </Descriptions.Item>
                <Descriptions.Item label="当前阶段">
                  <StatusPill tone={handoffPhaseMeta(lookupResult.phase).tone}>
                    {handoffPhaseMeta(lookupResult.phase).label}
                  </StatusPill>
                </Descriptions.Item>
                <Descriptions.Item label="操作 UUID (回执)">
                  <MonoText copyable>{lookupResult.operation}</MonoText>
                </Descriptions.Item>
                <Descriptions.Item label="关联交还回执 UUID (release)">
                  {lookupResult.release ? (
                    <MonoText copyable>{lookupResult.release}</MonoText>
                  ) : (
                    '-'
                  )}
                </Descriptions.Item>
                <Descriptions.Item label="所有权代次 (owner_epoch)">
                  <MonoText>{lookupResult.owner_epoch ?? '-'}</MonoText>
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
                    '-'
                  )}
                </Descriptions.Item>
                <Descriptions.Item label="后端详情">
                  {lookupResult.detail || '-'}
                </Descriptions.Item>
              </Descriptions>

              {lookupResult.phase === 'released' && statusTarget && (
                <Button
                  type="primary"
                  icon={<ImportOutlined />}
                  onClick={() => {
                    const target = statusTarget;
                    setStatusTarget(null);
                    setAcquireTarget(target);
                    setAcquireReleaseUuid(lookupResult.operation);
                    setAcquireError(null);
                  }}
                >
                  使用此回执发起带库接管 (Acquire)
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
