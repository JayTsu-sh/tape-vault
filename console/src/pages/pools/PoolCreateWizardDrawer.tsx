import React, { useEffect, useState } from 'react';
import {
  Alert,
  Button,
  Checkbox,
  Descriptions,
  Drawer,
  Input,
  InputNumber,
  Select,
  Space,
  Steps,
  Switch,
  Table,
  Tag,
  Typography,
} from 'antd';
import type { ColumnsType } from 'antd/es/table';
import { MonoText } from '@/components/MonoText';
import { StatusPill } from '@/components/StatusPill';
import { formatUserFacingError } from '@/services/http';
import { DEFAULT_POOL_POLICY, previewCreatePool } from '@/services/poolsApi';
import type {
  CreatePoolPayload,
  PoolCreatePreviewResponse,
  PoolCreatePreviewTape,
} from '@/services/poolsApi';
import { generateOperationUuid } from '@/services/tasksApi';
import type { LibrarySummary } from '@/services/types';
import { listLogicalLibraries } from '@/services/logicalLibrariesApi';
import type { LogicalLibraryRecord } from '@/services/logicalLibrariesApi';
import { MEDIA_CODES, PoolTapePicker } from './PoolTapePicker';

export interface PoolCreateWizardDrawerProps {
  open: boolean;
  libraries: LibrarySummary[];
  initialLibrarySerial: string | null;
  initialLogicalLibrary?: string;
  getNamespaceForLibrary: (serial: string) => Promise<string | null>;
  submitting: boolean;
  submitError: string | null;
  onClose: () => void;
  onSubmit: (params: {
    librarySerial: string;
    namespace: string;
    logicalLibrary?: string;
    payload: CreatePoolPayload;
  }) => Promise<void>;
}

const previewReasons: Record<string, string> = {
  assigned: '已分配至其他磁带池',
  reserved: '磁带或归位槽已被占用',
  not_observed: '库存中未找到该磁带',
  out_of_scope: '不属于所选带库',
  home_unknown: '归位槽未知',
  home_conflict: '归位槽冲突',
  cleaning: '清洗带',
  not_in_storage: '请先移入存储槽',
  media_restriction: '不符合介质限制',
};

export function PoolCreateWizardDrawer(props: PoolCreateWizardDrawerProps) {
  return props.open ? <PoolCreateWizard {...props} /> : null;
}

const PoolCreateWizard: React.FC<PoolCreateWizardDrawerProps> = ({
  open,
  libraries,
  initialLibrarySerial,
  initialLogicalLibrary,
  getNamespaceForLibrary,
  submitting,
  submitError,
  onClose,
  onSubmit,
}) => {
  const [step, setStep] = useState<number>(0);

  const [librarySerial, setLibrarySerial] = useState(
    initialLibrarySerial || (libraries.length === 1 ? libraries[0].library_serial : ''),
  );
  const [logicalLibrary, setLogicalLibrary] = useState(
    initialLibrarySerial ? initialLogicalLibrary : undefined,
  );
  const [scope, setScope] = useState<{
    namespace: string;
    options: LogicalLibraryRecord[];
    partitioned: boolean;
    driveSerials: Map<number, string>;
  }>();
  const [scopeError, setScopeError] = useState('');
  const [retryScope, setRetryScope] = useState(0);
  const library = libraries.find((l) => l.library_serial === librarySerial);
  const logical = scope?.options.find((ll) => ll.id === logicalLibrary);
  const scopeReady = !!library && !!scope && (!scope.partitioned || !!logical);

  const [name, setName] = useState<string>('');
  const [fileLimit, setFileLimit] = useState<number>(1000000);
  const [mediaRestriction, setMediaRestriction] = useState<string>(
    DEFAULT_POOL_POLICY.media_restriction,
  );
  const [mountLimit, setMountLimit] = useState<number>(DEFAULT_POOL_POLICY.mount_limit);
  const [lowSpaceEnabled, setLowSpaceEnabled] = useState<boolean>(
    DEFAULT_POOL_POLICY.low_space_warning_enabled,
  );
  const [lowSpaceThreshold, setLowSpaceThreshold] = useState<number>(
    DEFAULT_POOL_POLICY.low_space_warning_threshold,
  );
  const [noSpaceEnabled, setNoSpaceEnabled] = useState<boolean>(
    DEFAULT_POOL_POLICY.no_space_warning_enabled,
  );

  const [selected, setSelected] = useState<string[]>([]);
  const [emptyPool, setEmptyPool] = useState(false);
  const [inventoryReady, setInventoryReady] = useState(false);
  const isTapeBacked = selected.length > 0;
  const [retryPreview, setRetryPreview] = useState(0);
  const [confirmFormat, setConfirmFormat] = useState<boolean>(false);
  const [previewLoading, setPreviewLoading] = useState<boolean>(false);
  const [previewResult, setPreviewResult] = useState<PoolCreatePreviewResponse | null>(null);
  const [previewError, setPreviewError] = useState<string | null>(null);

  const [draftPoolId] = useState(() => generateOperationUuid());
  const [draftCreatedAt] = useState(() => Date.now());
  const [stepError, setStepError] = useState<string | null>(null);

  useEffect(() => {
    if (!librarySerial || step !== 0) return;
    const controller = new AbortController();
    const { signal } = controller;
    setScope(undefined);
    setScopeError('');
    async function loadScope() {
      const namespace = await getNamespaceForLibrary(librarySerial);
      if (signal.aborted) return;
      if (!namespace) throw new Error('当前物理带库上下文未就绪');
      const summaryFlag = library?.logical_partitioning_enabled;
      const count = library?.logical_library_count ?? 0;
      const driveSerials = new Map<number, string>();
      if (summaryFlag === false && !count) {
        setScope({ namespace, options: [], partitioned: false, driveSerials });
        setLogicalLibrary(undefined);
        return;
      }
      const result = await listLogicalLibraries(librarySerial, namespace, signal);
      if (signal.aborted) return;
      if (
        !result ||
        result.library_serial !== librarySerial ||
        result.namespace !== namespace ||
        !Array.isArray(result.items) ||
        result.items.some((ll) => !ll.id || (ll.library_serial && ll.library_serial !== librarySerial))
      ) {
        throw new Error('逻辑带库查询结果与所选物理带库不一致');
      }
      const options = result.items;
      const partitioned = !!(
        options.length ||
        count ||
        summaryFlag ||
        result.logical_partitioning_enabled
      );
      // A loaded tape must belong to the logical library by both drive and home slot.
      const observation = result.inventory?.observation as
        { drives?: { address: number; serial: string }[] } | undefined;
      for (const drive of observation?.drives ?? []) {
        driveSerials.set(drive.address, drive.serial);
      }
      setScope({ namespace, options, partitioned, driveSerials });
      setLogicalLibrary((current) =>
        options.length === 1
          ? options[0].id
          : options.some((item) => item.id === current)
            ? current
            : undefined,
      );
    }
    void loadScope().catch((err) => {
      if (!signal.aborted) setScopeError(formatUserFacingError(err));
    });
    return () => controller.abort();
  }, [
    step,
    librarySerial,
    library?.logical_partitioning_enabled,
    library?.logical_library_count,
    getNamespaceForLibrary,
    retryScope,
  ]);

  const getLibraryDisplay = (serial: string): string => {
    const found = libraries.find((l) => l.library_serial === serial);
    if (found?.name && found.name !== found.library_serial) {
      return `${found.name} (${found.library_serial})`;
    }
    return serial || '—';
  };

  useEffect(() => {
    if (step !== 2 || !scope || !selected.length) return;
    let cancelled = false;
    setPreviewLoading(true);
    setPreviewResult(null);
    setPreviewError(null);
    setConfirmFormat(false);
    void previewCreatePool(
      librarySerial,
      scope.namespace,
      {
        version: 1,
        name: name.trim(),
        file_limit: fileLimit,
        tapes: selected,
      },
      logical?.id,
    )
      .then((res) => {
        if (cancelled) return;
        if (
          res.library_serial !== librarySerial ||
          res.namespace !== scope.namespace ||
          (res.logical_library !== undefined && (res.logical_library ?? undefined) !== logical?.id) ||
          res.name !== name.trim() ||
          res.file_limit !== fileLimit ||
          res.tapes?.length !== selected.length ||
          !selected.every((key) => res.tapes.some((t) => t.barcode === key))
        ) {
          throw new Error('预检结果与本次建池信息不一致，请重新预检');
        }
        setPreviewResult(res);
      })
      .catch((err) => {
        if (!cancelled) setPreviewError(formatUserFacingError(err));
      })
      .finally(() => {
        if (!cancelled) setPreviewLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [step, retryPreview, scope, librarySerial, logical, name, fileLimit, selected]);

  const previewPassed =
    emptyPool ||
    (isTapeBacked &&
      previewResult?.status === 'eligible' &&
      previewResult.name_available &&
      previewResult.tapes.every((t) => t.status === 'eligible'));
  const canAdvance =
    scopeReady &&
    (step === 0 ||
      (step === 1 ? emptyPool || (inventoryReady && isTapeBacked) : previewPassed && !previewLoading));

  const handleNext = () => {
    if (!canAdvance) return;
    if (!name.trim()) {
      setStepError('请填写磁带池名称');
      return;
    }
    if (!Number.isSafeInteger(fileLimit) || fileLimit <= 0) {
      setStepError('文件上限必须为正整数');
      return;
    }
    setStepError(null);
    setStep(step + 1);
  };

  const handleBack = () => {
    setConfirmFormat(false);
    setPreviewResult(null);
    setPreviewLoading(false);
    setPreviewError(null);
    setInventoryReady(false);
    if (step === 1) {
      setSelected([]);
      setEmptyPool(false);
    }
    setStep(step - 1);
  };

  const handleConfirmSubmit = async () => {
    if (!scope || !canAdvance || step !== 3 || submitting) return;
    const payload: CreatePoolPayload = {
      version: 1,
      id: draftPoolId,
      name: name.trim(),
      file_limit: fileLimit,
      created_at_millis: draftCreatedAt,
      policy: {
        media_restriction: mediaRestriction.trim() || 'none',
        mount_limit: mountLimit,
        low_space_warning_enabled: lowSpaceEnabled,
        low_space_warning_threshold: lowSpaceThreshold,
        no_space_warning_enabled: noSpaceEnabled,
      },
      tapes: selected,
      confirm_format: isTapeBacked ? confirmFormat : false,
    };
    await onSubmit({
      librarySerial,
      namespace: scope.namespace,
      logicalLibrary: logical?.id,
      payload,
    });
  };

  const previewColumns: ColumnsType<PoolCreatePreviewTape> = [
    {
      title: '条码',
      dataIndex: 'barcode',
      key: 'barcode',
      render: (barcode: string) => <MonoText>{barcode}</MonoText>,
    },
    {
      title: '预检状态',
      dataIndex: 'status',
      key: 'status',
      render: (status: string) =>
        status === 'eligible' ? (
          <StatusPill tone="ok">可纳入 (eligible)</StatusPill>
        ) : status === 'blocked' ? (
          <StatusPill tone="error">被拒 (blocked)</StatusPill>
        ) : (
          <StatusPill tone="error">{previewReasons[status] ? '被拒' : status}</StatusPill>
        ),
    },
    {
      title: '原因说明',
      key: 'reason',
      render: (_, record) => record.detail || record.reason || previewReasons[record.status] || '—',
    },
  ];

  const selectedLogicalLibName = logical?.name ?? '物理库直管';

  return (
    <Drawer
      open={open}
      onClose={onClose}
      width={780}
      destroyOnHidden
      title="创建普通磁带池"
      footer={
        <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
          <Button onClick={onClose} disabled={submitting}>
            取消
          </Button>
          <Space>
            {step > 0 && (
              <Button onClick={handleBack} disabled={submitting}>
                上一步
              </Button>
            )}
            {step < 3 ? (
              <Button type="primary" onClick={() => void handleNext()} disabled={!canAdvance}>
                下一步
              </Button>
            ) : (
              <Button
                type="primary"
                loading={submitting}
                disabled={!canAdvance}
                onClick={() => void handleConfirmSubmit()}
              >
                {isTapeBacked ? '确认提交选带建池' : '确认创建空池'}
              </Button>
            )}
          </Space>
        </div>
      }
    >
      <Space direction="vertical" size={16} style={{ width: '100%' }}>
        <Steps
          size="small"
          current={step}
          items={[
            { title: '基本信息' },
            { title: '选择磁带' },
            { title: '预检查' },
            { title: '确认创建' },
          ]}
        />

        {stepError && <Alert type="error" showIcon message={stepError} />}
        {submitError && <Alert type="error" showIcon message="提交建池失败" description={submitError} />}

        {step === 0 && (
          <Space direction="vertical" size={14} style={{ width: '100%' }}>
            <div>
              <Typography.Text strong style={{ display: 'block', marginBottom: 6 }}>
                所属物理带库（必选）
              </Typography.Text>
              <Select
                aria-label="选择所属物理带库"
                style={{ width: '100%' }}
                value={librarySerial || undefined}
                placeholder="请选择物理带库"
                onChange={(val) => {
                  setScope(undefined);
                  setScopeError('');
                  setLibrarySerial(val);
                  setLogicalLibrary(undefined);
                }}
                options={libraries.map((lib) => ({
                  value: lib.library_serial,
                  label: getLibraryDisplay(lib.library_serial),
                }))}
              />
            </div>

            {librarySerial && !scope && !scopeError && (
              <Typography.Text type="secondary">正在查询带库范围…</Typography.Text>
            )}
            {scopeError && (
              <Alert
                type="error"
                showIcon
                message="无法确认带库范围"
                description={scopeError}
                action={<Button onClick={() => setRetryScope((n) => n + 1)}>重试</Button>}
              />
            )}
            {scope?.partitioned &&
              (scope.options.length ? (
                <div>
                  <Typography.Text strong style={{ display: 'block', marginBottom: 6 }}>
                    所属逻辑带库（必选）
                  </Typography.Text>
                  <Select
                    aria-label="选择所属逻辑带库"
                    style={{ width: '100%' }}
                    value={logicalLibrary}
                    placeholder="请选择逻辑带库"
                    onChange={setLogicalLibrary}
                    options={scope.options.map((ll) => ({ value: ll.id, label: ll.name }))}
                  />
                </div>
              ) : (
                <Alert
                  type="warning"
                  showIcon
                  message="已启用逻辑划分，请先创建逻辑带库"
                  action={<Button onClick={() => setRetryScope((n) => n + 1)}>刷新</Button>}
                />
              ))}
            <div>
              <Typography.Text strong style={{ display: 'block', marginBottom: 6 }}>
                磁带池名称（必填）
              </Typography.Text>
              <Input
                aria-label="磁带池名称"
                value={name}
                onChange={(e) => setName(e.target.value)}
                placeholder="例如：archive-pool-01"
              />
            </div>
            <div>
              <Typography.Text strong style={{ display: 'block', marginBottom: 6 }}>
                文件上限
              </Typography.Text>
              <InputNumber
                aria-label="文件上限"
                style={{ width: '100%' }}
                min={1}
                value={fileLimit}
                onChange={(v) => setFileLimit(Number(v ?? 1000000))}
              />
            </div>
            <div>
              <Typography.Text strong style={{ display: 'block', marginBottom: 6 }}>
                介质限制
              </Typography.Text>
              <Select
                aria-label="介质限制"
                style={{ width: '100%' }}
                value={mediaRestriction}
                onChange={setMediaRestriction}
                options={[
                  { value: 'none', label: '不限制' },
                  ...MEDIA_CODES.map((value) => ({
                    value,
                    label: value.startsWith('L') ? 'LTO-' + value.slice(1) + ' (' + value + ')' : value,
                  })),
                ]}
              />
            </div>
            <div>
              <Typography.Text strong style={{ display: 'block', marginBottom: 6 }}>
                挂载限制（0 表示不限制）
              </Typography.Text>
              <InputNumber
                aria-label="挂载限制"
                style={{ width: '100%' }}
                min={0}
                value={mountLimit}
                onChange={(v) => setMountLimit(Number(v ?? 0))}
              />
            </div>
            <Space size={24} wrap>
              <Space>
                <Switch checked={lowSpaceEnabled} onChange={setLowSpaceEnabled} />
                <span>开启低空间提醒</span>
              </Space>
              <Space>
                <span>低空间阈值 (GiB)：</span>
                <InputNumber
                  min={0}
                  disabled={!lowSpaceEnabled}
                  value={lowSpaceThreshold}
                  onChange={(v) => setLowSpaceThreshold(Number(v ?? 0))}
                />
              </Space>
              <Space>
                <Switch checked={noSpaceEnabled} onChange={setNoSpaceEnabled} />
                <span>开启无空间提醒</span>
              </Space>
            </Space>
          </Space>
        )}

        {step === 1 && scope && (
          <Space direction="vertical" size={14} style={{ width: '100%' }}>
            <Space wrap>
              <Typography.Text strong>
                {getLibraryDisplay(librarySerial)} / {selectedLogicalLibName}
              </Typography.Text>
              {mediaRestriction !== 'none' && <Tag>介质限制 {mediaRestriction}</Tag>}
            </Space>
            <Checkbox
              checked={emptyPool}
              onChange={(e) => {
                setSelected([]);
                setInventoryReady(false);
                setEmptyPool(e.target.checked);
              }}
            >
              创建空磁带池，稍后再添加磁带
            </Checkbox>
            {!emptyPool && (
              <PoolTapePicker
                serial={librarySerial}
                namespace={scope.namespace}
                logical={logical}
                driveSerials={scope.driveSerials}
                mediaRestriction={mediaRestriction}
                selected={selected}
                setSelected={setSelected}
                onReady={setInventoryReady}
              />
            )}
          </Space>
        )}

        {step === 2 && (
          <Space direction="vertical" size={14} style={{ width: '100%' }}>
            {!isTapeBacked ? (
              <Alert
                type="success"
                showIcon
                message="空池创建无需介质预检"
                description="未选择初始磁带，下一步确认后将直接同步创建空磁带池。"
              />
            ) : (
              <>
                <Alert
                  type="info"
                  showIcon
                  message="预检仅检查当前可判断条件"
                  description="预检依据当前库存与池状态判断各盘磁带是否可纳入；遇到格式未知的介质仍须在执行阶段进一步验证。"
                  action={
                    <Button
                      size="small"
                      loading={previewLoading}
                      onClick={() => setRetryPreview((n) => n + 1)}
                    >
                      重新预检
                    </Button>
                  }
                />

                {previewError && (
                  <Alert type="error" showIcon message="预检请求失败" description={previewError} />
                )}

                {previewResult && (
                  <>
                    <Space>
                      <span>预检结果：</span>
                      {previewPassed ? (
                        <StatusPill tone="ok">全部可纳入</StatusPill>
                      ) : (
                        <StatusPill tone="error">存在被拒项</StatusPill>
                      )}
                      {previewResult.tapes.some((t) => t.status !== 'eligible') && (
                        <Button
                          size="small"
                          onClick={() => {
                            setSelected(
                              previewResult.tapes
                                .filter((t) => t.status === 'eligible')
                                .map((t) => t.barcode),
                            );
                            handleBack();
                          }}
                        >
                          移除被拒磁带并返回选带
                        </Button>
                      )}
                      {!previewResult.name_available && <Tag color="red">池名称不可用</Tag>}
                    </Space>

                    {previewResult.detail && (
                      <Alert
                        type={!previewPassed ? 'error' : 'info'}
                        showIcon
                        message={previewResult.detail}
                      />
                    )}

                    <Table<PoolCreatePreviewTape>
                      rowKey="barcode"
                      size="small"
                      loading={previewLoading}
                      columns={previewColumns}
                      dataSource={previewResult.tapes ?? []}
                      pagination={false}
                    />
                  </>
                )}

                <div
                  style={{
                    border: '1px solid #d9d9d9',
                    borderRadius: 6,
                    padding: 12,
                    background: '#fafafa',
                  }}
                >
                  <Typography.Text strong style={{ display: 'block', marginBottom: 8 }}>
                    介质处理方式（请明确确认）
                  </Typography.Text>
                  <Space direction="vertical" size={8} style={{ width: '100%' }}>
                    <Typography.Text style={{ fontSize: 13 }}>
                      • <strong>保留已有卷</strong>
                      （默认，不勾选下方授权）：仅纳管或保留已有有效卷，不自动初始化空介质。
                    </Typography.Text>
                    <Checkbox
                      disabled={!previewPassed}
                      checked={confirmFormat}
                      onChange={(e) => setConfirmFormat(e.target.checked)}
                    >
                      <strong>授权初始化空介质</strong>（仅在确认允许格式化所选空介质时勾选，默认不勾选）
                    </Checkbox>
                  </Space>
                </div>
              </>
            )}
          </Space>
        )}

        {step === 3 && (
          <Space direction="vertical" size={14} style={{ width: '100%' }}>
            <Alert
              type={isTapeBacked && confirmFormat ? 'warning' : 'info'}
              showIcon
              message={isTapeBacked ? '选带建池将按池 UUID 异步执行' : '即将同步创建空磁带池'}
              description={
                isTapeBacked
                  ? '提交后将按下方固定建池 UUID 追踪进度，收到成功结果后磁带池才可用。若遇超时或页面重开，请使用该 UUID 查询进度，切勿重复创建。'
                  : '空磁带池创建完成后将立即显示在列表中。'
              }
            />
            <Descriptions bordered size="small" column={1}>
              <Descriptions.Item label="建池 UUID（固定）">
                <MonoText copyable>{draftPoolId}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="所属物理带库">
                {getLibraryDisplay(librarySerial)}
              </Descriptions.Item>
              <Descriptions.Item label="所属逻辑带库">{selectedLogicalLibName}</Descriptions.Item>
              <Descriptions.Item label="磁带池名称">{name.trim()}</Descriptions.Item>
              <Descriptions.Item label="文件上限">
                <MonoText>{String(fileLimit)}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="介质限制 / 挂载限制">
                {mediaRestriction.trim() || 'none'} / {mountLimit}
              </Descriptions.Item>
              <Descriptions.Item label="初始磁带">
                {isTapeBacked ? `${selected.length} 盘（${selected.join(', ')}）` : '空池（0 盘）'}
              </Descriptions.Item>
              {isTapeBacked && (
                <Descriptions.Item label="介质初始化授权">
                  {confirmFormat ? (
                    <Tag color="red">已授权初始化空介质</Tag>
                  ) : (
                    <Tag color="blue">保留已有卷（不初始化空介质）</Tag>
                  )}
                </Descriptions.Item>
              )}
            </Descriptions>
          </Space>
        )}
      </Space>
    </Drawer>
  );
};
