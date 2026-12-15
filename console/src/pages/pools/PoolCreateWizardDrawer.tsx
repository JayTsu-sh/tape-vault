import React, { useEffect, useMemo, useRef, useState } from 'react';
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
import {
  DEFAULT_POOL_POLICY,
  listLogicalLibraryOptions,
  previewCreatePool,
} from '@/services/poolsApi';
import type {
  CreatePoolPayload,
  LogicalLibraryOption,
  PoolCreatePreviewResponse,
  PoolCreatePreviewTape,
} from '@/services/poolsApi';
import { generateOperationUuid } from '@/services/tasksApi';
import type { LibrarySummary } from '@/services/types';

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

const MAX_SELECT_TAPES = 100;

function parseBarcodes(raw: string): string[] {
  const seen = new Set<string>();
  const result: string[] = [];
  raw
    .split(/[\s,，;；]+/)
    .map((item) => item.trim())
    .filter((item) => item.length > 0)
    .forEach((barcode) => {
      if (!seen.has(barcode)) {
        seen.add(barcode);
        result.push(barcode);
      }
    });
  return result;
}

export const PoolCreateWizardDrawer: React.FC<PoolCreateWizardDrawerProps> = ({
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

  // Step 1: Scope
  const [librarySerial, setLibrarySerial] = useState<string>('');
  const [logicalLibraries, setLogicalLibraries] = useState<LogicalLibraryOption[]>([]);
  const [logicalLibrary, setLogicalLibrary] = useState<string | undefined>(undefined);
  const [scopeLoading, setScopeLoading] = useState<boolean>(false);

  // Step 2: Name & Policy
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

  // Step 3: Optional Tapes (0 for empty pool, or 1–100)
  const [tapesText, setTapesText] = useState<string>('');

  // Step 4: Precheck & Format Authorization (NEVER pre-selected!)
  const [confirmFormat, setConfirmFormat] = useState<boolean>(false);
  const [previewLoading, setPreviewLoading] = useState<boolean>(false);
  const [previewResult, setPreviewResult] = useState<PoolCreatePreviewResponse | null>(null);
  const [previewError, setPreviewError] = useState<string | null>(null);

  // Step 5: Stable pool UUID per wizard session (prevents duplicate create on timeout/reopen — AC10)
  const draftPoolIdRef = useRef<string>(generateOperationUuid());
  const draftCreatedAtRef = useRef<number>(Date.now());
  const [stepError, setStepError] = useState<string | null>(null);

  useEffect(() => {
    if (open) {
      setStep(0);
      const defaultSerial =
        initialLibrarySerial || (libraries.length === 1 ? libraries[0].library_serial : '');
      setLibrarySerial(defaultSerial);
      setLogicalLibrary(initialLibrarySerial ? initialLogicalLibrary : undefined);
      setName('');
      setFileLimit(1000000);
      setMediaRestriction(DEFAULT_POOL_POLICY.media_restriction);
      setMountLimit(DEFAULT_POOL_POLICY.mount_limit);
      setLowSpaceEnabled(DEFAULT_POOL_POLICY.low_space_warning_enabled);
      setLowSpaceThreshold(DEFAULT_POOL_POLICY.low_space_warning_threshold);
      setNoSpaceEnabled(DEFAULT_POOL_POLICY.no_space_warning_enabled);
      setTapesText('');
      setConfirmFormat(false);
      setPreviewResult(null);
      setPreviewError(null);
      setStepError(null);
      draftPoolIdRef.current = generateOperationUuid();
      draftCreatedAtRef.current = Date.now();
    }
  }, [open, initialLibrarySerial, initialLogicalLibrary, libraries]);

  // Load logical library options when target physical library changes
  useEffect(() => {
    if (!open || !librarySerial) {
      setLogicalLibraries([]);
      return undefined;
    }
    let cancelled = false;
    setScopeLoading(true);
    void getNamespaceForLibrary(librarySerial)
      .then((ns) => {
        if (cancelled || !ns) {
          return [];
        }
        return listLogicalLibraryOptions(librarySerial, ns);
      })
      .then((opts) => {
        if (!cancelled) {
          setLogicalLibraries(opts);
        }
      })
      .catch(() => {
        if (!cancelled) {
          setLogicalLibraries([]);
        }
      })
      .finally(() => {
        if (!cancelled) {
          setScopeLoading(false);
        }
      });
    return () => {
      cancelled = true;
    };
  }, [open, librarySerial, getNamespaceForLibrary]);

  const parsedTapes = useMemo(() => parseBarcodes(tapesText), [tapesText]);
  const isTapeBacked = parsedTapes.length > 0;

  const getLibraryDisplay = (serial: string): string => {
    const found = libraries.find((l) => l.library_serial === serial);
    if (found?.name && found.name !== found.library_serial) {
      return `${found.name} (${found.library_serial})`;
    }
    return serial || '—';
  };

  const runPreview = async (): Promise<boolean> => {
    if (!librarySerial) {
      setPreviewError('请先锁定物理带库');
      return false;
    }
    const ns = await getNamespaceForLibrary(librarySerial);
    if (!ns) {
      setPreviewError('当前物理带库上下文未就绪，请稍后重试');
      return false;
    }
    setPreviewLoading(true);
    setPreviewError(null);
    try {
      const res = await previewCreatePool(
        librarySerial,
        ns,
        {
          version: 1,
          name: name.trim(),
          file_limit: fileLimit,
          tapes: parsedTapes,
        },
        logicalLibrary,
      );
      setPreviewResult(res);
      return true;
    } catch (err) {
      setPreviewResult(null);
      setPreviewError(formatUserFacingError(err));
      return false;
    } finally {
      setPreviewLoading(false);
    }
  };

  const handleNext = async () => {
    setStepError(null);
    if (step === 0) {
      if (!librarySerial) {
        setStepError('请先选择目标物理带库');
        return;
      }
      setStep(1);
      return;
    }
    if (step === 1) {
      if (!name.trim()) {
        setStepError('请填写磁带池名称');
        return;
      }
      if (!fileLimit || fileLimit <= 0) {
        setStepError('文件上限必须为正整数');
        return;
      }
      setStep(2);
      return;
    }
    if (step === 2) {
      if (parsedTapes.length > MAX_SELECT_TAPES) {
        setStepError(`单次建池最多选择 ${MAX_SELECT_TAPES} 盘磁带，当前已输入 ${parsedTapes.length} 盘`);
        return;
      }
      setPreviewResult(null);
      setPreviewError(null);
      setStep(3);
      if (parsedTapes.length > 0) {
        void runPreview();
      }
      return;
    }
    if (step === 3) {
      if (isTapeBacked) {
        if (!previewResult) {
          setStepError('请先完成介质预检再进入下一步');
          return;
        }
        if (previewResult.status === 'blocked' || !previewResult.name_available) {
          setStepError('预检存在被拒项，请先处理被拒条码或名称冲突后再重新预检');
          return;
        }
        const blockedTapes = (previewResult.tapes ?? []).filter((t) => t.status === 'blocked');
        if (blockedTapes.length > 0) {
          setStepError('预检包含被拒磁带，请移除或处理后再重新预检');
          return;
        }
      }
      setStep(4);
    }
  };

  const handleConfirmSubmit = async () => {
    setStepError(null);
    if (!librarySerial) {
      setStepError('请先锁定物理带库');
      return;
    }
    const ns = await getNamespaceForLibrary(librarySerial);
    if (!ns) {
      setStepError('当前物理带库上下文未就绪，请稍后重试');
      return;
    }
    const payload: CreatePoolPayload = {
      version: 1,
      id: draftPoolIdRef.current,
      name: name.trim(),
      file_limit: fileLimit,
      created_at_millis: draftCreatedAtRef.current,
      policy: {
        media_restriction: mediaRestriction.trim() || 'none',
        mount_limit: mountLimit,
        low_space_warning_enabled: lowSpaceEnabled,
        low_space_warning_threshold: lowSpaceThreshold,
        no_space_warning_enabled: noSpaceEnabled,
      },
      tapes: parsedTapes,
      confirm_format: isTapeBacked ? confirmFormat : false,
    };
    await onSubmit({
      librarySerial,
      namespace: ns,
      logicalLibrary,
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
          <StatusPill tone="neutral">{status}</StatusPill>
        ),
    },
    {
      title: '原因说明',
      key: 'reason',
      render: (_, record) => record.detail || record.reason || '—',
    },
  ];

  const hasBlockedPreview =
    isTapeBacked &&
    previewResult !== null &&
    (previewResult.status === 'blocked' ||
      !previewResult.name_available ||
      (previewResult.tapes ?? []).some((t) => t.status === 'blocked'));

  const selectedLogicalLibName =
    logicalLibraries.find((ll) => ll.id === logicalLibrary)?.name ??
    (logicalLibrary || '物理库直管');

  return (
    <Drawer
      open={open}
      onClose={onClose}
      width={680}
      destroyOnHidden
      title="创建普通磁带池"
      footer={
        <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
          <Button onClick={onClose} disabled={submitting}>
            取消
          </Button>
          <Space>
            {step > 0 && (
              <Button onClick={() => setStep((s) => Math.max(0, s - 1))} disabled={submitting}>
                上一步
              </Button>
            )}
            {step < 4 ? (
              <Button
                type="primary"
                onClick={() => void handleNext()}
                disabled={previewLoading || (step === 3 && hasBlockedPreview)}
              >
                下一步
              </Button>
            ) : (
              <Button
                type="primary"
                loading={submitting}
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
            { title: '锁定范围' },
            { title: '名称与策略' },
            { title: '可选磁带' },
            { title: '预检' },
            { title: '确认提交' },
          ]}
        />

        {stepError && <Alert type="error" showIcon message={stepError} />}
        {submitError && (
          <Alert type="error" showIcon message="提交建池失败" description={submitError} />
        )}

        {/* Step 1: 锁定范围 */}
        {step === 0 && (
          <Space direction="vertical" size={14} style={{ width: '100%' }}>
            <Alert
              type="info"
              showIcon
              message="每次建池必须锁定具体物理带库"
              description="若该物理带库已启用逻辑划分，请选择目标逻辑带库；未启用逻辑划分时将直接归属物理库直管。"
            />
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
                  setLibrarySerial(val);
                  setLogicalLibrary(undefined);
                }}
                options={libraries.map((lib) => ({
                  value: lib.library_serial,
                  label: getLibraryDisplay(lib.library_serial),
                }))}
              />
            </div>

            <div>
              <Typography.Text strong style={{ display: 'block', marginBottom: 6 }}>
                所属逻辑带库（可选）
              </Typography.Text>
              <Select
                aria-label="选择所属逻辑带库"
                allowClear
                loading={scopeLoading}
                style={{ width: '100%' }}
                value={logicalLibrary}
                placeholder={
                  logicalLibraries.length > 0
                    ? '选择逻辑带库（留空为物理库直管）'
                    : '当前物理库未启用逻辑划分（物理库直管）'
                }
                disabled={!librarySerial || logicalLibraries.length === 0}
                onChange={(val) => setLogicalLibrary(val || undefined)}
                options={logicalLibraries.map((ll) => ({
                  value: ll.id,
                  label: ll.name,
                }))}
              />
            </div>
          </Space>
        )}

        {/* Step 2: 名称与策略 */}
        {step === 1 && (
          <Space direction="vertical" size={14} style={{ width: '100%' }}>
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
              <Input
                aria-label="介质限制"
                value={mediaRestriction}
                onChange={(e) => setMediaRestriction(e.target.value)}
                placeholder="none / LTO8 / LTO9"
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

        {/* Step 3: 可选磁带 */}
        {step === 2 && (
          <Space direction="vertical" size={14} style={{ width: '100%' }}>
            <Alert
              type="info"
              showIcon
              message="空池与选带建池"
              description="留空将同步创建空磁带池；输入 1 至 100 盘磁带条码（空格、逗号或换行分隔）将进入预检，并按池 UUID 异步执行建池。"
            />
            <div>
              <Typography.Text strong style={{ display: 'block', marginBottom: 6 }}>
                磁带条码列表（可选，1–100 盘）
              </Typography.Text>
              <Input.TextArea
                aria-label="选带条码输入"
                rows={5}
                value={tapesText}
                onChange={(e) => setTapesText(e.target.value)}
                placeholder="留空创建空池；或输入条码，如：T00001L8, T00002L8"
              />
              <Typography.Text
                type={parsedTapes.length > MAX_SELECT_TAPES ? 'danger' : 'secondary'}
                style={{ display: 'block', marginTop: 6, fontSize: 12 }}
              >
                已解析 {parsedTapes.length} / {MAX_SELECT_TAPES} 盘磁带
              </Typography.Text>
            </div>
          </Space>
        )}

        {/* Step 4: 预检 */}
        {step === 3 && (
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
                    <Button size="small" loading={previewLoading} onClick={() => void runPreview()}>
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
                      {previewResult.status === 'eligible' && previewResult.name_available ? (
                        <StatusPill tone="ok">全部可纳入</StatusPill>
                      ) : (
                        <StatusPill tone="error">存在被拒项</StatusPill>
                      )}
                      {!previewResult.name_available && <Tag color="red">池名称不可用</Tag>}
                    </Space>

                    {previewResult.detail && (
                      <Alert
                        type={hasBlockedPreview ? 'error' : 'info'}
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
                      • <strong>保留已有卷</strong>（默认，不勾选下方授权）：仅纳管或保留已有有效卷，不自动初始化空介质。
                    </Typography.Text>
                    <Checkbox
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

        {/* Step 5: 确认提交 */}
        {step === 4 && (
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
                <MonoText copyable>{draftPoolIdRef.current}</MonoText>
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
                {isTapeBacked ? `${parsedTapes.length} 盘（${parsedTapes.join(', ')}）` : '空池（0 盘）'}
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
