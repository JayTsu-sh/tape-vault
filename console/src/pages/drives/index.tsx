import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  Alert,
  Button,
  Card,
  Checkbox,
  Descriptions,
  Drawer,
  Input,
  Select,
  Space,
  Spin,
  Switch,
  Table,
  Tabs,
  Tooltip,
  Typography,
  message,
} from 'antd';
import type { ColumnsType } from 'antd/es/table';
import { ReloadOutlined } from '@ant-design/icons';
import { useLibraryContext } from '@/context/LibraryContext';
import { useTaskTracker } from '@/context/TaskTrackerContext';
import { MonoText } from '@/components/MonoText';
import { StatusPill } from '@/components/StatusPill';
import type { StatusPillTone } from '@/components/StatusPill';
import { formatApiError } from '@/services/http';
import { generateOperationUuid } from '@/services/tasksApi';
import type { InventoryObservation } from '@/services/types';
import {
  DEFAULT_DRIVE_POLICY,
  buildDrivePolicyRequest,
  getDrive,
  getDrivePolicy,
  getNode,
  listDrives,
  listLogicalLibraryOptions,
  listNodes,
  normalizeDriveRole,
  parseDriveRole,
} from '@/services/drivesApi';
import type {
  ClusterNodeRecord,
  DriveItem,
  DrivePolicy,
  DriveRoleFlag,
  LogicalLibraryOption,
} from '@/services/drivesApi';

const DRIVE_STATE_META: Record<string, { label: string; tone: StatusPillTone }> = {
  ready: { label: '就绪 (ready)', tone: 'ok' },
  idle: { label: '空闲 (idle)', tone: 'ok' },
  recovering: { label: '恢复中 (recovering)', tone: 'warning' },
  unavailable: { label: '不可用 (unavailable)', tone: 'error' },
  releasing: { label: '交还中 (releasing)', tone: 'warning' },
  released: { label: '已交还 (released)', tone: 'neutral' },
  loading: { label: '接管中 (loading)', tone: 'warning' },
  blocked: { label: '受阻 (blocked)', tone: 'error' },
  failed: { label: '异常 (failed)', tone: 'error' },
};

const ROLE_OPTIONS: Array<{ label: string; value: DriveRoleFlag }> = [
  { label: '写入 (m)', value: 'm' },
  { label: '读取 (r)', value: 'r' },
  { label: '维护 (g)', value: 'g' },
];

const ROLE_LABELS: Record<DriveRoleFlag, string> = {
  m: '写入',
  r: '读取',
  g: '维护',
};

function getDriveStateMeta(state: string | undefined): { label: string; tone: StatusPillTone } {
  if (!state) {
    return { label: '未知', tone: 'neutral' };
  }
  return DRIVE_STATE_META[state] ?? { label: state, tone: 'neutral' };
}

function extractLoadedBarcode(drive: DriveItem): string | null {
  const candidates = [drive.barcode, drive.loaded_barcode, drive.tape, drive.media];
  for (const candidate of candidates) {
    if (typeof candidate === 'string' && candidate.trim().length > 0) {
      return candidate;
    }
  }
  return null;
}

function extractLoadedDisplay(drive: DriveItem): string | null {
  return extractLoadedBarcode(drive) ?? (drive.volume || null);
}

function describeRole(role: string): string {
  const flags = parseDriveRole(role);
  if (flags.length === 0) {
    return '-';
  }
  return flags.map((flag) => ROLE_LABELS[flag]).join(' / ');
}

function formatIso(iso: string | null | undefined): string {
  if (!iso) {
    return '-';
  }
  try {
    return new Date(iso).toLocaleString('zh-CN', { hour12: false });
  } catch {
    return iso;
  }
}

const DrivesPage: React.FC = () => {
  const { selectedLibrary, namespace, epoch, contextLoading, isReadOnly } = useLibraryContext();
  const { submitManagedMutation, subscribeTaskTerminal } = useTaskTracker();
  const [msgApi, msgContextHolder] = message.useMessage();

  const [activeTab, setActiveTab] = useState<'drives' | 'nodes'>('drives');

  // Drives state
  const [drives, setDrives] = useState<DriveItem[]>([]);
  const [policyMap, setPolicyMap] = useState<Record<string, DrivePolicy>>({});
  const [policyErrorMap, setPolicyErrorMap] = useState<Record<string, string>>({});
  const [logicalLibraries, setLogicalLibraries] = useState<LogicalLibraryOption[]>([]);
  const [selectedLogicalLibrary, setSelectedLogicalLibrary] = useState<string | undefined>(
    undefined,
  );
  const [statusFilter, setStatusFilter] = useState<string>('all');
  const [serialSearch, setSerialSearch] = useState<string>('');
  const [drivesLoading, setDrivesLoading] = useState<boolean>(false);
  const [drivesError, setDrivesError] = useState<string | null>(null);
  const [policyUnknownWarning, setPolicyUnknownWarning] = useState<string | null>(null);

  // Drive Detail Drawer state
  const [detailDrive, setDetailDrive] = useState<DriveItem | null>(null);
  const [detailPolicy, setDetailPolicy] = useState<DrivePolicy | null>(null);
  const [detailPolicyError, setDetailPolicyError] = useState<string | null>(null);
  const [detailLoading, setDetailLoading] = useState<boolean>(false);
  const [detailError, setDetailError] = useState<string | null>(null);

  // Drive Policy Edit Drawer state
  const [editDrive, setEditDrive] = useState<DriveItem | null>(null);
  const [editPolicyLoading, setEditPolicyLoading] = useState<boolean>(false);
  const [editRevision, setEditRevision] = useState<number>(0);
  const [editEnabled, setEditEnabled] = useState<boolean>(true);
  const [editRoles, setEditRoles] = useState<DriveRoleFlag[]>(['m', 'r', 'g']);
  const [editSubmitting, setEditSubmitting] = useState<boolean>(false);
  const [editError, setEditError] = useState<string | null>(null);

  // Nodes state
  const [nodes, setNodes] = useState<ClusterNodeRecord[]>([]);
  const [activeNodeId, setActiveNodeId] = useState<number | null>(null);
  const [nodesObservation, setNodesObservation] = useState<InventoryObservation | null>(null);
  const [nodesLoading, setNodesLoading] = useState<boolean>(false);
  const [nodesError, setNodesError] = useState<string | null>(null);

  // Node Detail Drawer state
  const [detailNode, setDetailNode] = useState<ClusterNodeRecord | null>(null);
  const [detailNodeLoading, setDetailNodeLoading] = useState<boolean>(false);
  const [detailNodeError, setDetailNodeError] = useState<string | null>(null);

  const drivesReqIdRef = useRef(0);
  const nodesReqIdRef = useRef(0);

  // Reset filters and drawers when active physical library changes
  useEffect(() => {
    setSelectedLogicalLibrary(undefined);
    setStatusFilter('all');
    setSerialSearch('');
    setDetailDrive(null);
    setEditDrive(null);
    setDetailNode(null);
    setPolicyErrorMap({});
    setPolicyUnknownWarning(null);
  }, [selectedLibrary]);

  // Fetch logical library options for filter dropdown
  useEffect(() => {
    if (!selectedLibrary || !namespace) {
      setLogicalLibraries([]);
      return;
    }
    let cancelled = false;
    void listLogicalLibraryOptions(selectedLibrary, namespace)
      .then((options) => {
        if (!cancelled) {
          setLogicalLibraries(options);
        }
      })
      .catch(() => {
        if (!cancelled) {
          setLogicalLibraries([]);
        }
      });
    return () => {
      cancelled = true;
    };
  }, [selectedLibrary, namespace]);

  const fetchDrivesData = useCallback(async () => {
    if (!selectedLibrary || !namespace) {
      setDrives([]);
      setPolicyMap({});
      setPolicyErrorMap({});
      return;
    }
    const reqId = ++drivesReqIdRef.current;
    setDrivesLoading(true);
    setDrivesError(null);
    try {
      const res = await listDrives(selectedLibrary, namespace, selectedLogicalLibrary);
      if (drivesReqIdRef.current !== reqId) {
        return;
      }
      const items = res.items ?? [];
      setDrives(items);

      // Hydrate policy for each drive: Drive-HA mode omits policy on /drives, so fetch /admin/policy
      const initialMap: Record<string, DrivePolicy> = {};
      const needPolicyFetch: DriveItem[] = [];
      for (const item of items) {
        if (item.policy) {
          initialMap[item.serial] = item.policy;
        } else {
          needPolicyFetch.push(item);
        }
      }

      if (needPolicyFetch.length === 0) {
        setPolicyMap(initialMap);
        setPolicyErrorMap({});
      } else {
        const settled = await Promise.allSettled(
          needPolicyFetch.map((item) =>
            getDrivePolicy(selectedLibrary, item.serial, { silent: true }).then((p) => ({
              serial: item.serial,
              policy: p.policy,
            })),
          ),
        );
        if (drivesReqIdRef.current !== reqId) {
          return;
        }
        const merged: Record<string, DrivePolicy> = { ...initialMap };
        const errMap: Record<string, string> = {};
        settled.forEach((result, idx) => {
          const serial = needPolicyFetch[idx].serial;
          if (result.status === 'fulfilled') {
            merged[serial] = result.value.policy;
          } else {
            errMap[serial] = formatApiError(result.reason);
          }
        });
        setPolicyMap(merged);
        setPolicyErrorMap(errMap);
      }
    } catch (err) {
      if (drivesReqIdRef.current !== reqId) {
        return;
      }
      setDrivesError(formatApiError(err));
      setDrives([]);
    } finally {
      if (drivesReqIdRef.current === reqId) {
        setDrivesLoading(false);
      }
    }
  }, [selectedLibrary, namespace, selectedLogicalLibrary]);

  const fetchNodesData = useCallback(async () => {
    if (!selectedLibrary || !namespace) {
      setNodes([]);
      setActiveNodeId(null);
      setNodesObservation(null);
      return;
    }
    const reqId = ++nodesReqIdRef.current;
    setNodesLoading(true);
    setNodesError(null);
    try {
      const res = await listNodes(selectedLibrary, namespace);
      if (nodesReqIdRef.current !== reqId) {
        return;
      }
      setNodes(res.items ?? []);
      setActiveNodeId(res.active_node ?? null);
      setNodesObservation(res.inventory_observation ?? null);
    } catch (err) {
      if (nodesReqIdRef.current !== reqId) {
        return;
      }
      setNodesError(formatApiError(err));
      setNodes([]);
    } finally {
      if (nodesReqIdRef.current === reqId) {
        setNodesLoading(false);
      }
    }
  }, [selectedLibrary, namespace]);

  useEffect(() => {
    void fetchDrivesData();
  }, [fetchDrivesData]);

  useEffect(() => {
    void fetchNodesData();
  }, [fetchNodesData]);

  // Refresh drives automatically when a drive policy task completes
  useEffect(() => {
    return subscribeTaskTerminal((task) => {
      if (
        task.library_serial === selectedLibrary &&
        task.request?.change?.kind === 'drive' &&
        task.status === 'succeeded'
      ) {
        void fetchDrivesData();
      }
    });
  }, [selectedLibrary, subscribeTaskTerminal, fetchDrivesData]);

  const openDriveDetail = useCallback(
    async (drive: DriveItem) => {
      setDetailDrive(drive);
      setDetailPolicy(policyMap[drive.serial] ?? drive.policy ?? null);
      setDetailPolicyError(policyErrorMap[drive.serial] ?? null);
      setDetailError(null);
      if (!selectedLibrary || !namespace) {
        return;
      }
      setDetailLoading(true);
      try {
        const [driveResult, policyResult] = await Promise.allSettled([
          getDrive(selectedLibrary, namespace, drive.serial, selectedLogicalLibrary),
          getDrivePolicy(selectedLibrary, drive.serial),
        ]);
        if (driveResult.status === 'fulfilled' && driveResult.value.item) {
          setDetailDrive(driveResult.value.item);
        }
        if (policyResult.status === 'fulfilled') {
          setDetailPolicy(policyResult.value.policy);
          setDetailPolicyError(null);
          setPolicyMap((prev) => ({ ...prev, [drive.serial]: policyResult.value.policy }));
          setPolicyErrorMap((prev) => {
            if (!(drive.serial in prev)) {
              return prev;
            }
            const next = { ...prev };
            delete next[drive.serial];
            return next;
          });
        } else {
          setDetailPolicyError(formatApiError(policyResult.reason));
        }
        if (driveResult.status === 'rejected' && policyResult.status === 'rejected') {
          setDetailError(formatApiError(driveResult.reason));
        }
      } finally {
        setDetailLoading(false);
      }
    },
    [selectedLibrary, namespace, selectedLogicalLibrary, policyMap, policyErrorMap],
  );

  const openPolicyEdit = useCallback(
    async (drive: DriveItem) => {
      const currentPolicy = policyMap[drive.serial] ?? drive.policy ?? DEFAULT_DRIVE_POLICY;
      setEditDrive(drive);
      setEditRevision(currentPolicy.revision);
      setEditEnabled(currentPolicy.enabled);
      setEditRoles(parseDriveRole(currentPolicy.role));
      setEditError(null);

      if (!selectedLibrary) {
        return;
      }
      setEditPolicyLoading(true);
      try {
        const latest = await getDrivePolicy(selectedLibrary, drive.serial);
        setEditRevision(latest.policy.revision);
        setEditEnabled(latest.policy.enabled);
        setEditRoles(parseDriveRole(latest.policy.role));
        setPolicyMap((prev) => ({ ...prev, [drive.serial]: latest.policy }));
      } catch (err) {
        setEditError(`拉取最新策略失败（将使用当前缓存值）：${formatApiError(err)}`);
      } finally {
        setEditPolicyLoading(false);
      }
    },
    [selectedLibrary, policyMap],
  );

  const handlePolicySubmit = useCallback(async () => {
    if (!editDrive || !selectedLibrary || !namespace || epoch === null) {
      setEditError('当前物理带库上下文未就绪，请稍后重试');
      return;
    }
    const normalizedRole = normalizeDriveRole(editRoles);
    if (!normalizedRole) {
      setEditError('请至少选择一个驱动器角色（m / r / g）');
      return;
    }

    setEditSubmitting(true);
    setEditError(null);

    const operation = generateOperationUuid();
    try {
      const request = buildDrivePolicyRequest({
        library: selectedLibrary,
        namespace,
        epoch,
        operation,
        serial: editDrive.serial,
        revision: editRevision,
        enabled: editEnabled,
        role: normalizedRole,
      });

      const outcome = await submitManagedMutation({
        operation,
        librarySerial: selectedLibrary,
        namespace,
        epoch,
        kind: 'drive',
        summary: `更新驱动器 ${editDrive.serial} 策略（${editEnabled ? '启用' : '禁用'} / ${normalizedRole}）`,
        method: 'POST',
        path: `/libraries/${encodeURIComponent(selectedLibrary)}/admin/requests`,
        body: request,
        statusPath: `/libraries/${encodeURIComponent(selectedLibrary)}/admin/tasks/${epoch}/${encodeURIComponent(operation)}`,
      });

      if (outcome.outcome === 'confirmed') {
        msgApi.success(`驱动器 ${editDrive.serial} 策略变更任务已受理`);
        setEditDrive(null);
      } else {
        setPolicyUnknownWarning(
          `驱动器 ${editDrive.serial} 策略变更请求结果未知（${formatApiError(outcome.error)}），已按原操作 ID（${operation}）保存为待核对意图。请前往「管理任务」页核对状态或按原 ID 重试。`,
        );
        setEditDrive(null);
      }
    } catch (err) {
      setEditError(formatApiError(err));
    } finally {
      setEditSubmitting(false);
    }
  }, [
    editDrive,
    selectedLibrary,
    namespace,
    epoch,
    editRoles,
    editRevision,
    editEnabled,
    submitManagedMutation,
    msgApi,
  ]);

  const openNodeDetail = useCallback(
    async (node: ClusterNodeRecord) => {
      setDetailNode(node);
      setDetailNodeError(null);
      if (!selectedLibrary || !namespace) {
        return;
      }
      setDetailNodeLoading(true);
      try {
        const res = await getNode(selectedLibrary, namespace, node.id);
        if (res.item) {
          setDetailNode(res.item);
        }
      } catch (err) {
        setDetailNodeError(formatApiError(err));
      } finally {
        setDetailNodeLoading(false);
      }
    },
    [selectedLibrary, namespace],
  );

  const statusOptions = useMemo(() => {
    const base = ['ready', 'idle', 'recovering', 'unavailable'];
    const observed = drives
      .map((d) => d.state)
      .filter((s): s is string => typeof s === 'string' && s.length > 0);
    const unique = Array.from(new Set([...base, ...observed]));
    return [
      { value: 'all', label: '全部状态' },
      ...unique.map((state) => ({
        value: state,
        label: getDriveStateMeta(state).label,
      })),
    ];
  }, [drives]);

  const filteredDrives = useMemo(() => {
    const activeLL = selectedLogicalLibrary
      ? logicalLibraries.find((ll) => ll.id === selectedLogicalLibrary)
      : undefined;
    const allowedSerials = activeLL ? new Set(activeLL.drives) : null;
    const keyword = serialSearch.trim().toLowerCase();

    return drives.filter((drive) => {
      if (allowedSerials && !allowedSerials.has(drive.serial)) {
        return false;
      }
      if (statusFilter !== 'all' && drive.state !== statusFilter) {
        return false;
      }
      if (keyword && !drive.serial.toLowerCase().includes(keyword)) {
        return false;
      }
      return true;
    });
  }, [drives, logicalLibraries, selectedLogicalLibrary, statusFilter, serialSearch]);

  const driveColumns: ColumnsType<DriveItem> = useMemo(
    () => [
      {
        title: '驱动器序列号',
        dataIndex: 'serial',
        key: 'serial',
        render: (serial: string) => <MonoText copyable>{serial}</MonoText>,
      },
      {
        title: '状态',
        dataIndex: 'state',
        key: 'state',
        width: 160,
        render: (state: string | undefined) => {
          const meta = getDriveStateMeta(state);
          return <StatusPill tone={meta.tone}>{meta.label}</StatusPill>;
        },
      },
      {
        title: '在载磁带 / Volume',
        key: 'loaded',
        render: (_: unknown, record: DriveItem) => {
          const display = extractLoadedDisplay(record);
          return <MonoText copyable={Boolean(display)}>{display}</MonoText>;
        },
      },
      {
        title: '所属节点',
        dataIndex: 'owner',
        key: 'owner',
        width: 120,
        render: (owner: number | null | undefined) =>
          owner !== null && owner !== undefined ? `节点 ${owner}` : '-',
      },
      {
        title: '启用状态',
        key: 'enabled',
        width: 130,
        render: (_: unknown, record: DriveItem) => {
          const policy = policyMap[record.serial] ?? record.policy;
          if (!policy) {
            const errMsg = policyErrorMap[record.serial];
            if (errMsg) {
              return (
                <Tooltip title={errMsg}>
                  <StatusPill tone="warning">策略读取失败</StatusPill>
                </Tooltip>
              );
            }
            return <StatusPill tone="neutral">-</StatusPill>;
          }
          return policy.enabled ? (
            <StatusPill tone="ok">已启用</StatusPill>
          ) : (
            <StatusPill tone="error">已禁用</StatusPill>
          );
        },
      },
      {
        title: '角色策略',
        key: 'role',
        width: 160,
        render: (_: unknown, record: DriveItem) => {
          const policy = policyMap[record.serial] ?? record.policy;
          if (!policy) {
            const errMsg = policyErrorMap[record.serial];
            if (errMsg) {
              return (
                <Tooltip title={errMsg}>
                  <Typography.Text type="warning">策略读取失败</Typography.Text>
                </Tooltip>
              );
            }
            return '-';
          }
          return (
            <Space size={6}>
              <MonoText>{policy.role}</MonoText>
              <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                ({describeRole(policy.role)})
              </Typography.Text>
            </Space>
          );
        },
      },
      {
        title: '操作',
        key: 'actions',
        width: 160,
        render: (_: unknown, record: DriveItem) => (
          <Space size={4}>
            <Button type="link" size="small" onClick={() => void openDriveDetail(record)}>
              详情
            </Button>
            <Button
              type="link"
              size="small"
              disabled={isReadOnly}
              onClick={() => void openPolicyEdit(record)}
            >
              编辑策略
            </Button>
          </Space>
        ),
      },
    ],
    [policyMap, policyErrorMap, isReadOnly, openDriveDetail, openPolicyEdit],
  );

  const nodeColumns: ColumnsType<ClusterNodeRecord> = useMemo(
    () => [
      {
        title: '节点 ID',
        dataIndex: 'id',
        key: 'id',
        width: 120,
        render: (id: number) => <MonoText>{String(id)}</MonoText>,
      },
      {
        title: '通信端点',
        dataIndex: 'endpoint',
        key: 'endpoint',
        render: (endpoint: string | undefined) => <MonoText copyable={Boolean(endpoint)}>{endpoint}</MonoText>,
      },
      {
        title: '活跃状态',
        key: 'active',
        width: 130,
        render: (_: unknown, record: ClusterNodeRecord) => {
          const isActive = Boolean(record.active || (activeNodeId !== null && record.id === activeNodeId));
          return isActive ? (
            <StatusPill tone="ok">活跃节点</StatusPill>
          ) : (
            <StatusPill tone="neutral">备节点</StatusPill>
          );
        },
      },
      {
        title: 'HA 资格',
        dataIndex: 'reported_eligible',
        key: 'reported_eligible',
        width: 130,
        render: (eligible: boolean | undefined) =>
          eligible ? (
            <StatusPill tone="ok">具备资格</StatusPill>
          ) : (
            <StatusPill tone="warning">未就绪</StatusPill>
          ),
      },
      {
        title: '上报驱动器数',
        dataIndex: 'reported_drives',
        key: 'reported_drives',
        width: 130,
        render: (count: number | undefined) => (typeof count === 'number' ? count : '-'),
      },
      {
        title: '操作',
        key: 'actions',
        width: 100,
        render: (_: unknown, record: ClusterNodeRecord) => (
          <Button type="link" size="small" onClick={() => void openNodeDetail(record)}>
            详情
          </Button>
        ),
      },
    ],
    [activeNodeId, openNodeDetail],
  );

  const drivesTabContent = (
    <Space direction="vertical" size={16} style={{ width: '100%' }}>
      <div
        style={{
          display: 'flex',
          flexWrap: 'wrap',
          gap: 12,
          alignItems: 'center',
          justifyContent: 'space-between',
        }}
      >
        <Space wrap size={12}>
          <Select
            aria-label="逻辑带库筛选"
            allowClear
            placeholder="全部逻辑带库"
            style={{ width: 220 }}
            value={selectedLogicalLibrary}
            onChange={(val) => setSelectedLogicalLibrary(val)}
            options={logicalLibraries.map((ll) => ({
              value: ll.id,
              label: ll.name,
            }))}
          />
          <Select
            aria-label="驱动器状态筛选"
            style={{ width: 180 }}
            value={statusFilter}
            onChange={(val) => setStatusFilter(val)}
            options={statusOptions}
          />
          <Input
            allowClear
            placeholder="按驱动器序列号搜索"
            style={{ width: 220 }}
            value={serialSearch}
            onChange={(e) => setSerialSearch(e.target.value)}
          />
        </Space>
        <Button
          icon={<ReloadOutlined />}
          onClick={() => void fetchDrivesData()}
          loading={drivesLoading}
        >
          刷新
        </Button>
      </div>

      {drivesError && (
        <Alert type="error" showIcon message="加载驱动器列表失败" description={drivesError} />
      )}

      {policyUnknownWarning && (
        <Alert
          type="warning"
          showIcon
          closable
          onClose={() => setPolicyUnknownWarning(null)}
          message="驱动器策略提交结果未知"
          description={policyUnknownWarning}
        />
      )}

      {Object.keys(policyErrorMap).length > 0 && (
        <Alert
          type="warning"
          showIcon
          message="部分驱动器策略读取失败"
          description={`以下驱动器未能获取策略配置：${Object.keys(policyErrorMap).join('、')}，请稍后刷新或进入详情核对。`}
        />
      )}

      <div className="tv-table-card">
        <Table<DriveItem>
          rowKey="serial"
          columns={driveColumns}
          dataSource={filteredDrives}
          loading={drivesLoading || contextLoading}
          pagination={false}
          size="middle"
          locale={{ emptyText: '当前筛选条件下暂无驱动器' }}
        />
      </div>
    </Space>
  );

  const nodesTabContent = (
    <Space direction="vertical" size={16} style={{ width: '100%' }}>
      <div
        style={{
          display: 'flex',
          flexWrap: 'wrap',
          gap: 12,
          alignItems: 'center',
          justifyContent: 'space-between',
        }}
      >
        <Space size={16} wrap>
          <Typography.Text type="secondary">
            当前活跃节点：
            <MonoText>{activeNodeId !== null ? `节点 ${activeNodeId}` : '-'}</MonoText>
          </Typography.Text>
          {nodesObservation?.observed_at && (
            <Typography.Text type="secondary">
              最近库存观测：{formatIso(nodesObservation.observed_at)}（Round{' '}
              {nodesObservation.round ?? '-'}）
            </Typography.Text>
          )}
        </Space>
        <Button
          icon={<ReloadOutlined />}
          onClick={() => void fetchNodesData()}
          loading={nodesLoading}
        >
          刷新
        </Button>
      </div>

      {nodesError && (
        <Alert type="error" showIcon message="加载集群节点失败" description={nodesError} />
      )}

      <div className="tv-table-card">
        <Table<ClusterNodeRecord>
          rowKey="id"
          columns={nodeColumns}
          dataSource={nodes}
          loading={nodesLoading || contextLoading}
          pagination={false}
          size="middle"
          locale={{ emptyText: '当前物理带库暂无集群节点记录' }}
        />
      </div>
    </Space>
  );

  const effectiveDetailPolicy = detailPolicy ?? detailDrive?.policy ?? null;

  return (
    <Space direction="vertical" size={16} style={{ width: '100%' }}>
      {msgContextHolder}
      <Card
        style={{ borderColor: '#e0e7ef', borderRadius: 6 }}
        title="驱动器与集群节点"
        extra={
          <Typography.Text type="secondary">
            物理带库：<MonoText>{selectedLibrary ?? '-'}</MonoText>
          </Typography.Text>
        }
      >
        <Tabs
          activeKey={activeTab}
          onChange={(key) => setActiveTab(key as 'drives' | 'nodes')}
          items={[
            { key: 'drives', label: '驱动器', children: drivesTabContent },
            { key: 'nodes', label: '集群节点', children: nodesTabContent },
          ]}
        />
      </Card>

      {/* Drive Detail Drawer */}
      <Drawer
        title={detailDrive ? `驱动器详情 · ${detailDrive.serial}` : '驱动器详情'}
        open={Boolean(detailDrive)}
        onClose={() => setDetailDrive(null)}
        width={520}
        extra={
          detailDrive && (
            <Button
              type="primary"
              size="small"
              disabled={isReadOnly}
              onClick={() => {
                const target = detailDrive;
                setDetailDrive(null);
                void openPolicyEdit(target);
              }}
            >
              编辑策略
            </Button>
          )
        }
      >
        {detailDrive && (
          <Spin spinning={detailLoading}>
            <Space direction="vertical" size={16} style={{ width: '100%' }}>
              {detailError && (
                <Alert type="warning" showIcon message="部分详情刷新失败" description={detailError} />
              )}

              <Descriptions title="实时状态" bordered size="small" column={1}>
                <Descriptions.Item label="物理带库">
                  <MonoText>{selectedLibrary}</MonoText>
                </Descriptions.Item>
                <Descriptions.Item label="驱动器序列号">
                  <MonoText copyable>{detailDrive.serial}</MonoText>
                </Descriptions.Item>
                <Descriptions.Item label="状态">
                  <StatusPill tone={getDriveStateMeta(detailDrive.state).tone}>
                    {getDriveStateMeta(detailDrive.state).label}
                  </StatusPill>
                </Descriptions.Item>
                <Descriptions.Item label="在载磁带条码">
                  <MonoText copyable={Boolean(extractLoadedBarcode(detailDrive))}>
                    {extractLoadedBarcode(detailDrive)}
                  </MonoText>
                </Descriptions.Item>
                <Descriptions.Item label="在载磁带 Volume UUID">
                  <MonoText copyable={Boolean(detailDrive.volume)}>{detailDrive.volume}</MonoText>
                </Descriptions.Item>
                <Descriptions.Item label="所属节点">
                  {detailDrive.owner !== null && detailDrive.owner !== undefined
                    ? `节点 ${detailDrive.owner}`
                    : '-'}
                </Descriptions.Item>
                <Descriptions.Item label="Owner Epoch">
                  {detailDrive.owner_epoch !== null && detailDrive.owner_epoch !== undefined
                    ? String(detailDrive.owner_epoch)
                    : '-'}
                </Descriptions.Item>
                {detailDrive.operation && (
                  <Descriptions.Item label="带库交还操作 ID">
                    <MonoText copyable>{detailDrive.operation}</MonoText>
                  </Descriptions.Item>
                )}
                {detailDrive.recall && (
                  <Descriptions.Item label="活跃回迁任务">
                    <Space direction="vertical" size={2}>
                      <MonoText copyable>{detailDrive.recall.operation}</MonoText>
                      <Typography.Text type="secondary">
                        状态：{detailDrive.recall.state} / Volume：{detailDrive.recall.volume}
                      </Typography.Text>
                    </Space>
                  </Descriptions.Item>
                )}
              </Descriptions>

              {effectiveDetailPolicy ? (
                <Descriptions title="驱动器策略" bordered size="small" column={1}>
                  <Descriptions.Item label="启用状态">
                    {effectiveDetailPolicy.enabled ? (
                      <StatusPill tone="ok">已启用</StatusPill>
                    ) : (
                      <StatusPill tone="error">已禁用</StatusPill>
                    )}
                  </Descriptions.Item>
                  <Descriptions.Item label="角色">
                    <Space size={8}>
                      <MonoText>{effectiveDetailPolicy.role}</MonoText>
                      <Typography.Text type="secondary">
                        ({describeRole(effectiveDetailPolicy.role)})
                      </Typography.Text>
                    </Space>
                  </Descriptions.Item>
                  <Descriptions.Item label="修订版本">
                    <MonoText>{String(effectiveDetailPolicy.revision)}</MonoText>
                  </Descriptions.Item>
                </Descriptions>
              ) : (
                <Alert
                  type="warning"
                  showIcon
                  message="策略读取失败"
                  description={detailPolicyError || '未能获取当前驱动器策略'}
                />
              )}
            </Space>
          </Spin>
        )}
      </Drawer>

      {/* Drive Policy Edit Drawer */}
      <Drawer
        title={editDrive ? `编辑驱动器策略 · ${editDrive.serial}` : '编辑驱动器策略'}
        open={Boolean(editDrive)}
        destroyOnHidden
        onClose={() => {
          if (!editSubmitting) {
            setEditDrive(null);
          }
        }}
        width={480}
        footer={
          <Space style={{ display: 'flex', justifyContent: 'flex-end' }}>
            <Button onClick={() => setEditDrive(null)} disabled={editSubmitting}>
              取消
            </Button>
            <Button
              type="primary"
              onClick={() => void handlePolicySubmit()}
              loading={editSubmitting}
              disabled={isReadOnly || editPolicyLoading || editRoles.length === 0}
            >
              提交策略变更
            </Button>
          </Space>
        }
      >
        {editDrive && (
          <Spin spinning={editPolicyLoading}>
            <Space direction="vertical" size={16} style={{ width: '100%' }}>
              {editError && (
                <Alert type="error" showIcon message="策略提交失败" description={editError} />
              )}

              <Descriptions bordered size="small" column={1}>
                <Descriptions.Item label="物理带库">
                  <MonoText>{selectedLibrary}</MonoText>
                </Descriptions.Item>
                <Descriptions.Item label="驱动器序列号">
                  <MonoText>{editDrive.serial}</MonoText>
                </Descriptions.Item>
                <Descriptions.Item label="当前策略修订版本">
                  <MonoText>{String(editRevision)}</MonoText>
                </Descriptions.Item>
                <Descriptions.Item label="管理代次 (Epoch)">
                  <MonoText>{epoch !== null ? String(epoch) : '-'}</MonoText>
                </Descriptions.Item>
              </Descriptions>

              <div>
                <Typography.Text strong style={{ display: 'block', marginBottom: 8 }}>
                  启用状态 (enabled)
                </Typography.Text>
                <Space>
                  <Switch
                    checked={editEnabled}
                    onChange={(checked) => setEditEnabled(checked)}
                    disabled={editSubmitting}
                  />
                  <Typography.Text type="secondary">
                    {editEnabled ? '已启用（参与调度）' : '已禁用（停止新任务调度）'}
                  </Typography.Text>
                </Space>
              </div>

              <div>
                <Typography.Text strong style={{ display: 'block', marginBottom: 8 }}>
                  驱动器角色 (role)
                </Typography.Text>
                <Checkbox.Group
                  options={ROLE_OPTIONS}
                  value={editRoles}
                  onChange={(vals) => setEditRoles(vals as DriveRoleFlag[])}
                  disabled={editSubmitting}
                />
                {editRoles.length === 0 && (
                  <Typography.Text type="danger" style={{ display: 'block', marginTop: 6 }}>
                    须至少选择一个角色（m / r / g）
                  </Typography.Text>
                )}
              </div>
            </Space>
          </Spin>
        )}
      </Drawer>

      {/* Cluster Node Detail Drawer */}
      <Drawer
        title={detailNode ? `集群节点详情 · 节点 ${detailNode.id}` : '集群节点详情'}
        open={Boolean(detailNode)}
        onClose={() => setDetailNode(null)}
        width={480}
      >
        {detailNode && (
          <Spin spinning={detailNodeLoading}>
            <Space direction="vertical" size={16} style={{ width: '100%' }}>
              {detailNodeError && (
                <Alert
                  type="warning"
                  showIcon
                  message="刷新节点详情失败"
                  description={detailNodeError}
                />
              )}

              <Descriptions title="节点信息" bordered size="small" column={1}>
                <Descriptions.Item label="物理带库">
                  <MonoText>{selectedLibrary}</MonoText>
                </Descriptions.Item>
                <Descriptions.Item label="节点 ID">
                  <MonoText>{String(detailNode.id)}</MonoText>
                </Descriptions.Item>
                <Descriptions.Item label="通信端点">
                  <MonoText copyable={Boolean(detailNode.endpoint)}>
                    {detailNode.endpoint}
                  </MonoText>
                </Descriptions.Item>
                <Descriptions.Item label="活跃状态">
                  {detailNode.active ||
                  (activeNodeId !== null && detailNode.id === activeNodeId) ? (
                    <StatusPill tone="ok">活跃节点</StatusPill>
                  ) : (
                    <StatusPill tone="neutral">备节点</StatusPill>
                  )}
                </Descriptions.Item>
                <Descriptions.Item label="HA 资格">
                  {detailNode.reported_eligible ? (
                    <StatusPill tone="ok">具备资格</StatusPill>
                  ) : (
                    <StatusPill tone="warning">未就绪</StatusPill>
                  )}
                </Descriptions.Item>
                <Descriptions.Item label="上报驱动器数">
                  {typeof detailNode.reported_drives === 'number'
                    ? String(detailNode.reported_drives)
                    : '-'}
                </Descriptions.Item>
              </Descriptions>

              {nodesObservation && (
                <Descriptions title="库存观测信息" bordered size="small" column={1}>
                  <Descriptions.Item label="观测时间">
                    {formatIso(nodesObservation.observed_at)}
                  </Descriptions.Item>
                  <Descriptions.Item label="观测主节点">
                    {nodesObservation.owner !== null && nodesObservation.owner !== undefined
                      ? `节点 ${nodesObservation.owner}`
                      : '-'}
                  </Descriptions.Item>
                  <Descriptions.Item label="观测轮次 (Round)">
                    {nodesObservation.round !== null && nodesObservation.round !== undefined
                      ? String(nodesObservation.round)
                      : '-'}
                  </Descriptions.Item>
                </Descriptions>
              )}
            </Space>
          </Spin>
        )}
      </Drawer>
    </Space>
  );
};

export default DrivesPage;
