import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  Alert,
  Button,
  Card,
  Descriptions,
  Drawer,
  Input,
  Select,
  Space,
  Spin,
  Table,
  Typography,
} from 'antd';
import type { ColumnsType } from 'antd/es/table';
import {
  CheckCircleOutlined,
  CloseCircleOutlined,
  InboxOutlined,
  MinusCircleOutlined,
  QuestionCircleOutlined,
  SearchOutlined,
  SyncOutlined,
  SwapOutlined,
} from '@ant-design/icons';
import { MonoText } from '@/components/MonoText';
import { PageHeaderBar, formatDisplayTime } from '@/components/PageHeaderBar';
import { StatusPill } from '@/components/StatusPill';
import type { StatusPillTone } from '@/components/StatusPill';
import { useLibraryContext } from '@/context/LibraryContext';
import { formatUserFacingError } from '@/services/http';
import {
  getDrive,
  listDrives,
  listLogicalLibraryOptions,
  normalizeDriveItem,
} from '@/services/drivesApi';
import type {
  LogicalLibraryOption,
  NormalizedDriveRecord,
} from '@/services/drivesApi';
import type { DriveMountState, DriveServiceState, LibrarySummary } from '@/services/types';

interface DriveRow extends NormalizedDriveRecord {
  _libraryName: string;
  _namespace: string;
}

const MOUNT_STATE_META: Record<
  DriveMountState,
  { label: string; tone: StatusPillTone; icon: React.ReactNode }
> = {
  loaded: { label: '已装带', tone: 'warning', icon: <InboxOutlined /> },
  empty: { label: '空闲', tone: 'ok', icon: <MinusCircleOutlined /> },
  unknown: { label: '未知', tone: 'neutral', icon: <QuestionCircleOutlined /> },
};

const SERVICE_STATE_META: Record<
  DriveServiceState,
  { label: string; tone: StatusPillTone; icon: React.ReactNode }
> = {
  idle: { label: '空闲', tone: 'ok', icon: <CheckCircleOutlined /> },
  ready: { label: '就绪', tone: 'ok', icon: <CheckCircleOutlined /> },
  recovering: { label: '恢复中', tone: 'warning', icon: <SyncOutlined /> },
  unavailable: { label: '不可用', tone: 'error', icon: <CloseCircleOutlined /> },
  unknown: { label: '未知', tone: 'neutral', icon: <QuestionCircleOutlined /> },
};

const HANDOFF_PHASE_META: Record<string, { label: string; tone: StatusPillTone }> = {
  releasing: { label: '交还中', tone: 'warning' },
  released: { label: '已交还', tone: 'neutral' },
  loading: { label: '接管中', tone: 'warning' },
  blocked: { label: '交还受阻', tone: 'error' },
  failed: { label: '交还失败', tone: 'error' },
};

function getHandoffMeta(phase: string): { label: string; tone: StatusPillTone } {
  const normalized = phase.trim().toLowerCase();
  return HANDOFF_PHASE_META[normalized] ?? { label: `交还阶段：${phase}`, tone: 'warning' };
}

function getLibraryDisplayName(lib?: LibrarySummary | null, fallbackSerial?: string): string {
  if (!lib) {
    return fallbackSerial ?? '—';
  }
  return lib.name && lib.name.trim() ? lib.name : lib.library_serial;
}

const DrivesPage: React.FC = () => {
  const {
    libraries,
    selectedLibrary,
    isAllLibraries,
    selectedLibrarySerial,
    activeLibrary,
    namespace,
    contextsByLibrary,
    contextLoading,
    getContextForLibrary,
    navigateWithScope,
  } = useLibraryContext();

  const [drives, setDrives] = useState<DriveRow[]>([]);
  const [logicalLibraries, setLogicalLibraries] = useState<LogicalLibraryOption[]>([]);
  const [selectedLogicalLibrary, setSelectedLogicalLibrary] = useState<string | undefined>(
    undefined,
  );
  const [mountStatusFilter, setMountStatusFilter] = useState<string>('all');
  const [serviceStatusFilter, setServiceStatusFilter] = useState<string>('all');
  const [serialSearch, setSerialSearch] = useState<string>('');
  const [drivesLoading, setDrivesLoading] = useState<boolean>(false);
  const [drivesError, setDrivesError] = useState<string | null>(null);
  const [failedLibraries, setFailedLibraries] = useState<string[]>([]);
  const [loadedLibraryCount, setLoadedLibraryCount] = useState<number>(0);
  const [pageRefreshedAt, setPageRefreshedAt] = useState<string | null>(null);

  // Read-only Drive Detail Drawer state
  const [detailDrive, setDetailDrive] = useState<DriveRow | null>(null);
  const [detailLoading, setDetailLoading] = useState<boolean>(false);
  const [detailError, setDetailError] = useState<string | null>(null);

  const drivesReqIdRef = useRef(0);
  const detailReqIdRef = useRef(0);
  const contextsByLibraryRef = useRef(contextsByLibrary);
  contextsByLibraryRef.current = contextsByLibrary;

  const libraryMap = useMemo(() => {
    const map = new Map<string, LibrarySummary>();
    for (const lib of libraries) {
      map.set(lib.library_serial, lib);
    }
    return map;
  }, [libraries]);

  // Reset filters and detail drawer when active physical library scope changes (AC02)
  useEffect(() => {
    setSelectedLogicalLibrary(undefined);
    setMountStatusFilter('all');
    setServiceStatusFilter('all');
    setSerialSearch('');
    setDetailDrive(null);
    setDetailError(null);
  }, [selectedLibrary]);

  // Fetch logical library options for single-library filter dropdown
  useEffect(() => {
    if (isAllLibraries || !selectedLibrarySerial || !namespace) {
      setLogicalLibraries([]);
      return;
    }
    const controller = new AbortController();
    let cancelled = false;
    void listLogicalLibraryOptions(selectedLibrarySerial, namespace, controller.signal)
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
      controller.abort();
    };
  }, [isAllLibraries, selectedLibrarySerial, namespace]);

  const fetchDrivesForLibrary = useCallback(
    async (
      serial: string,
      ns: string,
      logicalLibraryFilter?: string,
      signal?: AbortSignal,
    ): Promise<DriveRow[]> => {
      const [drivesRes, llOptions] = await Promise.all([
        listDrives(serial, ns, logicalLibraryFilter, signal),
        listLogicalLibraryOptions(serial, ns, signal).catch(() => [] as LogicalLibraryOption[]),
      ]);

      const llByDrive = new Map<string, { id: string; name: string }>();
      for (const ll of llOptions) {
        for (const driveSerial of ll.drives) {
          llByDrive.set(driveSerial, { id: ll.id, name: ll.name });
        }
      }

      const lib = libraryMap.get(serial);
      const displayName = getLibraryDisplayName(lib, serial);
      const fallbackObservedAt =
        drivesRes.inventory_observation?.observed_at ??
        lib?.inventory_collected_at ??
        lib?.inventory_observation?.observed_at ??
        null;

      return (drivesRes.items ?? []).map((raw) => ({
        ...normalizeDriveItem(raw, serial, fallbackObservedAt, llByDrive),
        _libraryName: displayName,
        _namespace: ns,
      }));
    },
    [libraryMap],
  );

  const fetchDrivesData = useCallback(
    async (signal?: AbortSignal) => {
      const reqId = ++drivesReqIdRef.current;

      if (!selectedLibrary) {
        setDrives([]);
        setDrivesError(null);
        setFailedLibraries([]);
        setLoadedLibraryCount(0);
        return;
      }

      if (!isAllLibraries && selectedLibrarySerial) {
        if (!namespace) {
          setDrives([]);
          return;
        }
        setDrivesLoading(true);
        setDrivesError(null);
        setFailedLibraries([]);
        try {
          const rows = await fetchDrivesForLibrary(
            selectedLibrarySerial,
            namespace,
            selectedLogicalLibrary,
            signal,
          );
          if (drivesReqIdRef.current !== reqId || signal?.aborted) {
            return;
          }
          setDrives(rows);
          setLoadedLibraryCount(1);
          setPageRefreshedAt(new Date().toISOString());
        } catch (err) {
          if (drivesReqIdRef.current !== reqId || signal?.aborted) {
            return;
          }
          setDrivesError(formatUserFacingError(err));
          setDrives([]);
          setLoadedLibraryCount(0);
        } finally {
          if (drivesReqIdRef.current === reqId && !signal?.aborted) {
            setDrivesLoading(false);
          }
        }
        return;
      }

      // ALL_LIBRARIES mode: aggregate across all physical libraries
      if (libraries.length === 0) {
        setDrives([]);
        setDrivesError(null);
        setFailedLibraries([]);
        setLoadedLibraryCount(0);
        return;
      }

      setDrivesLoading(true);
      setDrivesError(null);
      setFailedLibraries([]);

      const settled = await Promise.allSettled(
        libraries.map(async (lib) => {
          const cachedCtx = contextsByLibraryRef.current[lib.library_serial];
          const ctx = cachedCtx ?? (await getContextForLibrary(lib.library_serial));
          if (!ctx?.namespace) {
            throw new Error('物理带库上下文未就绪');
          }
          return fetchDrivesForLibrary(lib.library_serial, ctx.namespace, undefined, signal);
        }),
      );

      if (drivesReqIdRef.current !== reqId || signal?.aborted) {
        return;
      }

      const nextRows: DriveRow[] = [];
      const nextFailed: string[] = [];
      let okCount = 0;
      let firstErr: unknown = null;

      settled.forEach((result, idx) => {
        const serial = libraries[idx].library_serial;
        if (result.status === 'fulfilled') {
          okCount += 1;
          nextRows.push(...result.value);
        } else {
          nextFailed.push(serial);
          if (!firstErr) {
            firstErr = result.reason;
          }
        }
      });

      setDrives(nextRows);
      setFailedLibraries(nextFailed);
      setLoadedLibraryCount(okCount);
      if (okCount === 0 && firstErr) {
        setDrivesError(formatUserFacingError(firstErr));
      }
      setPageRefreshedAt(new Date().toISOString());
      setDrivesLoading(false);
    },
    [
      selectedLibrary,
      isAllLibraries,
      selectedLibrarySerial,
      namespace,
      selectedLogicalLibrary,
      libraries,
      getContextForLibrary,
      fetchDrivesForLibrary,
    ],
  );

  useEffect(() => {
    const controller = new AbortController();
    void fetchDrivesData(controller.signal);
    return () => {
      controller.abort();
    };
  }, [fetchDrivesData]);

  const openDriveDetail = useCallback(
    async (row: DriveRow) => {
      const reqId = ++detailReqIdRef.current;
      setDetailDrive(row);
      setDetailError(null);
      setDetailLoading(true);
      try {
        const res = await getDrive(
          row.library_serial,
          row._namespace,
          row.serial,
          selectedLogicalLibrary,
        );
        if (detailReqIdRef.current !== reqId) {
          return;
        }
        if (res.item) {
          const fallbackObservedAt = res.inventory_observation?.observed_at ?? row.observed_at;
          const normalized = normalizeDriveItem(res.item, row.library_serial, fallbackObservedAt);
          setDetailDrive({
            ...normalized,
            logical_library_id: normalized.logical_library_id ?? row.logical_library_id,
            logical_library_name: normalized.logical_library_name ?? row.logical_library_name,
            _libraryName: row._libraryName,
            _namespace: row._namespace,
          });
        }
      } catch (err) {
        if (detailReqIdRef.current !== reqId) {
          return;
        }
        setDetailError(formatUserFacingError(err));
      } finally {
        if (detailReqIdRef.current === reqId) {
          setDetailLoading(false);
        }
      }
    },
    [selectedLogicalLibrary],
  );

  const handleJumpToTape = useCallback(
    (librarySerial: string, barcode: string) => {
      navigateWithScope(`/tapes?barcode=${encodeURIComponent(barcode)}`, {
        librarySerial,
      });
    },
    [navigateWithScope],
  );

  const handleJumpToLibraryHandoff = useCallback(
    (librarySerial: string) => {
      navigateWithScope('/libraries', { librarySerial });
    },
    [navigateWithScope],
  );

  const filteredDrives = useMemo(() => {
    const q = serialSearch.trim().toLowerCase();
    return drives.filter((drive) => {
      if (mountStatusFilter !== 'all' && drive.mount_state !== mountStatusFilter) {
        return false;
      }
      if (serviceStatusFilter !== 'all') {
        if (serviceStatusFilter === 'handoff') {
          if (!drive.handoff_phase) {
            return false;
          }
        } else if (drive.service_state !== serviceStatusFilter) {
          return false;
        }
      }
      if (q) {
        const matchesSerial = drive.serial.toLowerCase().includes(q);
        const matchesBarcode = drive.barcode?.toLowerCase().includes(q) ?? false;
        const matchesLib =
          drive.library_serial.toLowerCase().includes(q) ||
          drive._libraryName.toLowerCase().includes(q);
        if (!matchesSerial && !matchesBarcode && !matchesLib) {
          return false;
        }
      }
      return true;
    });
  }, [drives, mountStatusFilter, serviceStatusFilter, serialSearch]);

  const renderMountState = (state: DriveMountState) => {
    const meta = MOUNT_STATE_META[state];
    return (
      <StatusPill tone={meta.tone}>
        <Space size={4}>
          {meta.icon}
          <span>{meta.label}</span>
        </Space>
      </StatusPill>
    );
  };

  const renderServiceState = (record: DriveRow) => {
    if (record.handoff_phase) {
      const handoff = getHandoffMeta(record.handoff_phase);
      return (
        <Space size={6} wrap>
          <StatusPill tone={handoff.tone}>
            <Space size={4}>
              <SwapOutlined />
              <span>{handoff.label}</span>
            </Space>
          </StatusPill>
          <Button
            type="link"
            size="small"
            style={{ padding: 0, height: 'auto' }}
            onClick={() => handleJumpToLibraryHandoff(record.library_serial)}
          >
            查看交还
          </Button>
        </Space>
      );
    }
    const meta = SERVICE_STATE_META[record.service_state];
    return (
      <StatusPill tone={meta.tone}>
        <Space size={4}>
          {meta.icon}
          <span>{meta.label}</span>
        </Space>
      </StatusPill>
    );
  };

  const columns: ColumnsType<DriveRow> = [
    {
      title: '序列号',
      dataIndex: 'serial',
      key: 'serial',
      render: (serial: string, record) => (
        <Button
          type="link"
          style={{ padding: 0, fontWeight: 500 }}
          onClick={() => {
            void openDriveDetail(record);
          }}
        >
          <MonoText>{serial}</MonoText>
        </Button>
      ),
    },
    {
      title: '物理库',
      key: 'library_serial',
      render: (_, record) => (
        <Space size={4} wrap>
          <span>{record._libraryName}</span>
          {record._libraryName !== record.library_serial && (
            <Typography.Text type="secondary" style={{ fontSize: 12 }}>
              (<MonoText>{record.library_serial}</MonoText>)
            </Typography.Text>
          )}
        </Space>
      ),
    },
    {
      title: '逻辑库',
      key: 'logical_library',
      render: (_, record) =>
        record.logical_library_name ? (
          <span>{record.logical_library_name}</span>
        ) : (
          <Typography.Text type="secondary">—</Typography.Text>
        ),
    },
    {
      title: '库内地址',
      dataIndex: 'address',
      key: 'address',
      width: 100,
      render: (address: number | null) =>
        address !== null ? (
          <MonoText>{String(address)}</MonoText>
        ) : (
          <Typography.Text type="secondary">—</Typography.Text>
        ),
    },
    {
      title: '装载状态',
      dataIndex: 'mount_state',
      key: 'mount_state',
      width: 110,
      render: (state: DriveMountState) => renderMountState(state),
    },
    {
      title: '磁带条码',
      dataIndex: 'barcode',
      key: 'barcode',
      render: (barcode: string | null, record) =>
        barcode ? (
          <Button
            type="link"
            size="small"
            style={{ padding: 0, height: 'auto' }}
            onClick={() => handleJumpToTape(record.library_serial, barcode)}
          >
            <MonoText>{barcode}</MonoText>
          </Button>
        ) : (
          <Typography.Text type="secondary">—</Typography.Text>
        ),
    },
    {
      title: '服务状态',
      key: 'service_state',
      render: (_, record) => renderServiceState(record),
    },
    {
      title: '观测时间',
      dataIndex: 'observed_at',
      key: 'observed_at',
      render: (observedAt: string | null) => (
        <MonoText>{formatDisplayTime(observedAt)}</MonoText>
      ),
    },
    {
      title: '操作',
      key: 'actions',
      width: 90,
      render: (_, record) => (
        <Button
          size="small"
          type="link"
          onClick={() => {
            void openDriveDetail(record);
          }}
        >
          详情
        </Button>
      ),
    },
  ];

  const unavailableLibraries = isAllLibraries
    ? failedLibraries
    : drivesError && selectedLibrarySerial && !selectedLogicalLibrary
      ? [selectedLibrarySerial]
      : [];
  const reportedSerials = unavailableLibraries.map((serial) => {
    const serials = libraryMap.get(serial)?.drive_serials;
    return serials?.length ? (
      <div key={serial}>{serial} 带库清单中的驱动器：{serials.join('、')}（实时状态不可用）</div>
    ) : null;
  });

  const headerInventoryState =
    !isAllLibraries && selectedLibrarySerial ? activeLibrary?.inventory_state ?? null : null;
  const headerInventoryCollectedAt =
    !isAllLibraries && selectedLibrarySerial
      ? activeLibrary?.inventory_collected_at ??
        activeLibrary?.inventory_observation?.observed_at ??
        null
      : null;

  return (
    <Space direction="vertical" size={16} style={{ width: '100%' }}>
      <PageHeaderBar
        title="驱动器"
        breadcrumbs={[{ title: '带库管理' }, { title: '驱动器' }]}
        subtitle="查看驱动器所在位置、磁带装载状态与服务状态（当前页面仅提供只读查看）。"
        inventoryCollectedAt={headerInventoryCollectedAt}
        inventoryState={headerInventoryState}
        pageRefreshedAt={pageRefreshedAt}
        refreshing={drivesLoading}
        onRefresh={() => {
          void fetchDrivesData();
        }}
      />

      {isAllLibraries && failedLibraries.length > 0 && loadedLibraryCount > 0 && (
        <Alert
          type="warning"
          showIcon
          message={`已获取 ${loadedLibraryCount}/${libraries.length} 座带库，统计仅含已加载的带库`}
          description={
            <>
              加载失败的物理带库：{failedLibraries.join('、')}
              {reportedSerials}
            </>
          }
          action={
            <Button
              size="small"
              onClick={() => {
                void fetchDrivesData();
              }}
            >
              重新加载
            </Button>
          }
        />
      )}

      {drivesError && (
        <Alert
          type="error"
          showIcon
          message="驱动器列表加载失败"
          description={
            <>
              {drivesError}
              {reportedSerials}
            </>
          }
        />
      )}

      <Card
        style={{ borderColor: '#e0e7ef', borderRadius: 6 }}
        title="驱动器列表"
        extra={
          <Space wrap>
            <Input
              allowClear
              prefix={<SearchOutlined />}
              placeholder="搜索驱动器序列号或磁带条码"
              value={serialSearch}
              onChange={(e) => setSerialSearch(e.target.value)}
              style={{ width: 220 }}
            />
            {!isAllLibraries && logicalLibraries.length > 0 && (
              <Select
                allowClear
                placeholder="筛选逻辑带库"
                value={selectedLogicalLibrary}
                onChange={(val) => setSelectedLogicalLibrary(val)}
                style={{ width: 160 }}
                options={logicalLibraries.map((ll) => ({
                  value: ll.id,
                  label: ll.name,
                }))}
              />
            )}
            <Select
              value={mountStatusFilter}
              onChange={(val) => setMountStatusFilter(val)}
              style={{ width: 140 }}
              options={[
                { value: 'all', label: '全部装载状态' },
                { value: 'loaded', label: '已装带' },
                { value: 'empty', label: '空闲' },
                { value: 'unknown', label: '未知' },
              ]}
            />
            <Select
              value={serviceStatusFilter}
              onChange={(val) => setServiceStatusFilter(val)}
              style={{ width: 140 }}
              options={[
                { value: 'all', label: '全部服务状态' },
                { value: 'ready', label: '就绪' },
                { value: 'idle', label: '空闲' },
                { value: 'recovering', label: '恢复中' },
                { value: 'unavailable', label: '不可用' },
                { value: 'handoff', label: '整库交还中' },
                { value: 'unknown', label: '未知' },
              ]}
            />
          </Space>
        }
      >
        <Table<DriveRow>
          rowKey={(row) => `${row.library_serial}:${row.serial}`}
          columns={columns}
          dataSource={filteredDrives}
          loading={drivesLoading || contextLoading}
          pagination={{ pageSize: 20, showSizeChanger: false }}
          locale={{ emptyText: drivesError ? '驱动器实时状态暂不可用' : '暂无驱动器记录' }}
        />
      </Card>

      {/* Read-Only Drive Detail Drawer (NO node/owner/authority/policy edit) */}
      <Drawer
        title={detailDrive ? `驱动器详情 · ${detailDrive.serial}` : '驱动器详情'}
        open={Boolean(detailDrive)}
        destroyOnHidden
        onClose={() => {
          setDetailDrive(null);
          setDetailError(null);
        }}
        width={560}
      >
        {detailDrive && (
          <Spin spinning={detailLoading}>
            <Space direction="vertical" size={16} style={{ width: '100%' }}>
              {detailError && (
                <Alert
                  type="error"
                  showIcon
                  message="加载驱动器详情失败"
                  description={detailError}
                />
              )}

              {detailDrive.handoff_phase && (
                <Alert
                  type="warning"
                  showIcon
                  message={`当前处于整库交还阶段：${getHandoffMeta(detailDrive.handoff_phase).label}`}
                  description="整库交还期间请前往物理带库页面查看交还进度与相关回执。"
                  action={
                    <Button
                      size="small"
                      type="primary"
                      ghost
                      onClick={() => handleJumpToLibraryHandoff(detailDrive.library_serial)}
                    >
                      查看交还
                    </Button>
                  }
                />
              )}

              <Descriptions title="基本信息" bordered size="small" column={1}>
                <Descriptions.Item label="驱动器序列号">
                  <MonoText copyable>{detailDrive.serial}</MonoText>
                </Descriptions.Item>
                <Descriptions.Item label="所属物理带库">
                  <Space size={6}>
                    <span>{detailDrive._libraryName}</span>
                    {detailDrive._libraryName !== detailDrive.library_serial && (
                      <MonoText>({detailDrive.library_serial})</MonoText>
                    )}
                  </Space>
                </Descriptions.Item>
                <Descriptions.Item label="所属逻辑带库">
                  {detailDrive.logical_library_name ?? '—'}
                </Descriptions.Item>
                <Descriptions.Item label="库内地址">
                  {detailDrive.address !== null ? (
                    <MonoText>{String(detailDrive.address)}</MonoText>
                  ) : (
                    '—'
                  )}
                </Descriptions.Item>
                <Descriptions.Item label="装载状态">
                  {renderMountState(detailDrive.mount_state)}
                </Descriptions.Item>
                <Descriptions.Item label="磁带条码">
                  {detailDrive.barcode ? (
                    <Button
                      type="link"
                      size="small"
                      style={{ padding: 0, height: 'auto' }}
                      onClick={() =>
                        handleJumpToTape(detailDrive.library_serial, detailDrive.barcode!)
                      }
                    >
                      <MonoText>{detailDrive.barcode}</MonoText>
                    </Button>
                  ) : (
                    '—'
                  )}
                </Descriptions.Item>
                <Descriptions.Item label="服务状态">
                  {renderServiceState(detailDrive)}
                </Descriptions.Item>
                {detailDrive.handoff_phase && (
                  <Descriptions.Item label="交还阶段">
                    <StatusPill tone={getHandoffMeta(detailDrive.handoff_phase).tone}>
                      {getHandoffMeta(detailDrive.handoff_phase).label}
                    </StatusPill>
                  </Descriptions.Item>
                )}
                <Descriptions.Item label="观测时间">
                  <MonoText>{formatDisplayTime(detailDrive.observed_at)}</MonoText>
                </Descriptions.Item>
              </Descriptions>

              <div>
                <Typography.Title level={5} style={{ marginTop: 0, marginBottom: 8 }}>
                  已确认的关联操作
                </Typography.Title>
                {detailDrive.related_operations.length === 0 ? (
                  <Typography.Text type="secondary">暂无已确认的关联操作</Typography.Text>
                ) : (
                  <Space direction="vertical" size={8} style={{ width: '100%' }}>
                    {detailDrive.related_operations.map((op) => (
                      <Descriptions key={op.operation} bordered size="small" column={1}>
                        <Descriptions.Item label="操作编号">
                          <MonoText copyable>{op.operation}</MonoText>
                        </Descriptions.Item>
                        {op.kind && (
                          <Descriptions.Item label="操作类型">{op.kind}</Descriptions.Item>
                        )}
                        {op.state && (
                          <Descriptions.Item label="当前状态">{op.state}</Descriptions.Item>
                        )}
                        {op.volume && (
                          <Descriptions.Item label="关联磁带">
                            <MonoText>{op.volume}</MonoText>
                          </Descriptions.Item>
                        )}
                      </Descriptions>
                    ))}
                  </Space>
                )}
              </div>
            </Space>
          </Spin>
        )}
      </Drawer>
    </Space>
  );
};

export default DrivesPage;
