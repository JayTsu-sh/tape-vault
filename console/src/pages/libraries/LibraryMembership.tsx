import React, { useEffect, useState } from 'react';
import {
  Alert,
  Button,
  Descriptions,
  Drawer,
  Empty,
  Input,
  Space,
  Spin,
  Steps,
  Table,
  Tag,
  Typography,
} from 'antd';
import { SearchOutlined } from '@ant-design/icons';
import { MonoText } from '@/components/MonoText';
import { getLibraryDisplayName } from '@/services/librariesApi';
import { listLogicalLibraries } from '@/services/logicalLibrariesApi';
import { listLibraryPools } from '@/services/poolsApi';
import {
  generateOperationUuid,
  extractTaskTarget,
  getTaskKind,
  getTaskKindLabel,
  listTasks,
  TASK_STATUS_LABELS,
} from '@/services/tasksApi';
import { isUnknownOutcomeError } from '@/services/pendingIntents';
import { previewPrefix } from '@/services/mockMode';
import { ApiError, formatUserFacingError } from '@/services/http';
import type { LibrarySummary } from '@/services/types';

import { availableLibraries, changeMembership } from '@/services/libraryMembershipApi';

type MembershipRequest = { operation: string; library: LibrarySummary; managed: boolean };

function useMembershipChange(scope: string) {
  const key = previewPrefix + 'tape-vault.membership.' + scope;
  const [original, setOriginal] = useState<MembershipRequest | null>(() => {
    try { return JSON.parse(localStorage.getItem(key) ?? 'null'); } catch { return null; }
  });
  const [busy, setBusy] = useState(false);
  const [failure, setFailure] = useState('');
  async function submit(library: LibrarySummary, managed: boolean, done: () => void) {
    if (busy) return;
    const request = original ?? { operation: generateOperationUuid(), library: JSON.parse(JSON.stringify(library)) as LibrarySummary, managed };
    const save = (value: MembershipRequest | null) => {
      setOriginal(value);
      try {
        if (value) localStorage.setItem(key, JSON.stringify(value));
        else localStorage.removeItem(key);
      } catch {
        // The open drawer retains the exact request if browser storage is unavailable.
      }
    };
    save(request);
    setBusy(true);
    setFailure('');
    try {
      await changeMembership(request.library, request.managed, request.operation);
      save(null);
      done();
    } catch (error) {
      const unknown = !!original || !(error instanceof ApiError) || isUnknownOutcomeError(error);
      if (!unknown) save(null);
      setFailure(unknown
        ? '操作结果尚未确认，请查询带库列表或按原请求重试。操作 ID ' + request.operation
        : formatUserFacingError(error));
    } finally {
      setBusy(false);
    }
  }
  return { busy, failure, original, uncertain: !!original, submit };
}

export function formatVendorModel(
  record: Pick<LibrarySummary, 'scsi_vendor_id' | 'model' | 'scsi_product_id'>,
): string {
  const vendor = record.scsi_vendor_id?.trim() ?? '';
  const model = (record.model ?? record.scsi_product_id ?? '').trim();
  if (vendor && model) {
    return model.toLowerCase().startsWith(vendor.toLowerCase()) ? model : `${vendor} ${model}`;
  }
  return model || vendor || '—';
}

function LibraryIdentity({ library }: { library: LibrarySummary }) {
  return (
    <Descriptions size="small" bordered column={2}>
      <Descriptions.Item label="带库名称">{getLibraryDisplayName(library)}</Descriptions.Item>
      <Descriptions.Item label="设备序列号">
        <MonoText>{library.library_serial}</MonoText>
      </Descriptions.Item>
      <Descriptions.Item label="厂商型号">{formatVendorModel(library)}</Descriptions.Item>
      <Descriptions.Item label="驱动器">{library.num_of_drives ?? '—'}</Descriptions.Item>
      <Descriptions.Item label="驱动器序列号" span={2}>
        <MonoText>{library.drive_serials?.join('、') || '—'}</MonoText>
      </Descriptions.Item>
      <Descriptions.Item label="存储槽">{library.num_of_slots ?? '—'}</Descriptions.Item>
      <Descriptions.Item label="运维槽位">{library.num_of_ieslots ?? '—'}</Descriptions.Item>
    </Descriptions>
  );
}

interface AddProps {
  managed: LibrarySummary[];
  readOnly: boolean;
  ready: boolean;
  onClose: () => void;
  onAdd: (library: LibrarySummary) => void;
}

export function AddLibraryDrawer({ managed, readOnly, ready, onClose, onAdd }: AddProps) {
  const mutation = useMembershipChange('add');
  const [step, setStep] = useState(mutation.original ? 2 : 0);
  const [search, setSearch] = useState('');
  const [selected, setSelected] = useState<LibrarySummary | undefined>(mutation.original?.library);
  const [alias, setAlias] = useState(mutation.original?.library.name ?? '');
  const [available, setAvailable] = useState<LibrarySummary[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState('');
  const [retry, setRetry] = useState(0);
  useEffect(() => {
    if (readOnly) return;
    const controller = new AbortController();
    setLoading(true);
    setError('');
    void availableLibraries(controller.signal)
      .then((items) => {
        if (!controller.signal.aborted) setAvailable(items);
      })
      .catch((err) => {
        if (!controller.signal.aborted) setError(formatUserFacingError(err));
      })
      .finally(() => {
        if (!controller.signal.aborted) setLoading(false);
      });
    return () => controller.abort();
  }, [retry, readOnly]);
  const managedSerials = new Set(managed.map((lib) => lib.library_serial));
  const candidates = available.filter((lib) => !managedSerials.has(lib.library_serial));
  const rows = [...candidates, ...managed].filter((lib) =>
    [lib.name, lib.library_serial, formatVendorModel(lib)].some((v) =>
      v?.toLowerCase().includes(search.trim().toLowerCase()),
    ),
  );
  const duplicate = !!selected && managedSerials.has(selected.library_serial);
  const name = alias.trim() || selected?.library_serial;
  const canAdvance = !!mutation.original || (ready && !!selected && !duplicate);
  const choose = (lib: LibrarySummary) => {
    if (managedSerials.has(lib.library_serial) || selected === lib) return;
    setSelected(lib);
    setAlias(lib.name ?? '');
  };

  return (
    <Drawer
      open
      width={748}
      title="添加物理带库"
      onClose={mutation.busy ? undefined : onClose}
      closable={!mutation.busy}
      footer={
        <div style={{ display: 'flex', justifyContent: 'space-between' }}>
          <Button disabled={mutation.busy} onClick={onClose}>
            取消
          </Button>
          <Space>
            {step > 0 && (
              <Button disabled={mutation.busy || mutation.uncertain} onClick={() => setStep(step - 1)}>
                上一步
              </Button>
            )}
            {step < 2 ? (
              <Button type="primary" disabled={!canAdvance} onClick={() => setStep(step + 1)}>
                下一步
              </Button>
            ) : (
              <Button
                type="primary"
                loading={mutation.busy}
                disabled={!canAdvance || readOnly}
                onClick={() => {
                  if (selected && canAdvance && !readOnly)
                    void mutation.submit({ ...selected, name }, true, () =>
                      onAdd({ ...selected, name }),
                    );
                }}
              >
                {readOnly ? '只读模式，无法添加' : mutation.uncertain ? '重试原请求' : '确认添加'}
              </Button>
            )}
          </Space>
        </div>
      }
    >
      <Space direction="vertical" size={20} style={{ width: '100%' }}>
        <Steps
          size="small"
          current={step}
          items={[{ title: '选择设备' }, { title: '核对资源' }, { title: '确认纳管' }]}
        />
        {mutation.failure && <Alert type="error" showIcon message={mutation.failure} />}
        {error && (
          <Alert
            type="error"
            showIcon
            message={error}
            action={<Button onClick={() => setRetry((n) => n + 1)}>重试</Button>}
          />
        )}
        {step === 0 && !loading && !error && !candidates.length && managed.length > 0 && (
          <Alert type="info" showIcon message="暂无可添加的设备，已纳管的带库无需重复添加。" />
        )}
        {selected?.registration_pending && (
          <Alert
            type="info"
            showIcon
            message="此设备可先登记，待服务接入并核验驱动器后才能执行带库操作。"
          />
        )}
        {!ready && (
          <Alert type="warning" showIcon message="尚未确认已纳管设备，请刷新物理带库列表后重试。" />
        )}
        {duplicate && <Alert type="error" showIcon message="这座带库已纳管，请重新选择设备。" />}
        {step === 0 && (
          <>
            <Input
              prefix={<SearchOutlined />}
              aria-label="搜索带库设备"
              placeholder="搜索名称、序列号或型号"
              allowClear
              value={search}
              onChange={(e) => {
                setSearch(e.target.value);
                setSelected(undefined);
              }}
            />
            <Table<LibrarySummary>
              rowKey="library_serial"
              loading={loading}
              dataSource={rows}
              size="small"
              pagination={{ pageSize: 8, hideOnSinglePage: true, showSizeChanger: false }}
              locale={{
                emptyText: (
                  <Empty
                    image={Empty.PRESENTED_IMAGE_SIMPLE}
                    description={search ? '没有匹配的设备' : '暂无可接入设备'}
                  />
                ),
              }}
              rowSelection={{
                type: 'radio',
                selectedRowKeys: selected ? [selected.library_serial] : [],
                getCheckboxProps: (lib) => ({
                  disabled: managedSerials.has(lib.library_serial),
                  'aria-label': '选择 ' + lib.library_serial,
                }),
                onSelect: choose,
              }}
              onRow={(lib) => ({
                onClick: () => choose(lib),
                style: { cursor: managedSerials.has(lib.library_serial) ? 'default' : 'pointer' },
              })}
              columns={[
                {
                  title: '带库名称 / 序列号',
                  render: (_, lib) => (
                    <Space direction="vertical" size={0}>
                      <Typography.Text strong>{getLibraryDisplayName(lib)}</Typography.Text>
                      {getLibraryDisplayName(lib) !== lib.library_serial && (
                        <MonoText>{lib.library_serial}</MonoText>
                      )}
                    </Space>
                  ),
                },
                { title: '厂商型号', render: (_, lib) => formatVendorModel(lib) },
                { title: '驱动器', render: (_, lib) => lib.num_of_drives ?? '—' },
                {
                  title: '管理状态',
                  render: (_, lib) =>
                    managedSerials.has(lib.library_serial) ? (
                      <Tag>已纳管</Tag>
                    ) : (
                      <Tag color="blue">可添加</Tag>
                    ),
                },
              ]}
            />
          </>
        )}
        {step === 1 && selected && (
          <>
            <div>
              <Typography.Title level={5}>带库显示名称</Typography.Title>
              <Input
                aria-label="带库显示名称"
                placeholder="留空使用设备序列号"
                maxLength={64}
                value={alias}
                onChange={(e) => setAlias(e.target.value)}
                allowClear
              />
            </div>
            <LibraryIdentity library={selected} />
            {!selected.registration_pending && (
              <Table
                size="small"
                pagination={false}
                rowKey="serial"
                dataSource={selected.drive_serials?.map((serial) => ({ serial }))}
                columns={[
                  {
                    title: '将一并纳管的驱动器',
                    dataIndex: 'serial',
                    render: (serial: string) => <MonoText>{serial}</MonoText>,
                  },
                  { title: '所属物理带库', render: () => name },
                ]}
              />
            )}
          </>
        )}
        {step === 2 && selected && (
          <>
            <LibraryIdentity library={{ ...selected, name }} />
            <Typography.Paragraph>
              请核对设备序列号和驱动器。添加带库不会创建磁带池、初始化磁带或移动介质。
            </Typography.Paragraph>
          </>
        )}
      </Space>
    </Drawer>
  );
}

interface Review {
  logical: string[];
  pools: string[];
  tasks: string[];
  morePools: boolean;
  moreTasks: boolean;
}

function RelatedItems({ items = [], more = false }: { items?: string[]; more?: boolean }) {
  return (
    <>
      <span>
        {items.length}
        {more && '（仅已加载部分）'}
      </span>
      {items.length > 0 && (
        <Typography.Paragraph
          style={{ marginBottom: 0 }}
          type="secondary"
          ellipsis={{ rows: 2, expandable: true, symbol: '展开' }}
        >
          {items.join('、')}
        </Typography.Paragraph>
      )}
    </>
  );
}

interface ReviewProps {
  library: LibrarySummary;
  details: boolean;
  readOnly: boolean;
  resolveNamespace: (lib: LibrarySummary) => Promise<string>;
  onClose: () => void;
  onRemove: () => void;
}

export function LibraryReviewDrawer({
  library,
  details,
  readOnly,
  resolveNamespace,
  onClose,
  onRemove,
}: ReviewProps) {
  const mutation = useMembershipChange('remove.' + library.library_serial);
  const pending = library.registration_pending;
  const serial = library.library_serial;
  const [typed, setTyped] = useState(mutation.original ? serial : '');
  const [retry, setRetry] = useState(0);
  const [error, setError] = useState('');
  const [review, setReview] = useState<Review>();
  useEffect(() => {
    if (details || pending) return;
    const controller = new AbortController();
    const { signal } = controller;
    setReview(undefined);
    setError('');
    async function check() {
      const ns = await resolveNamespace(library);
      if (signal.aborted) return;
      const logicalList = listLogicalLibraries(serial, ns, signal);
      const [logical, pools, tasks] = await Promise.all([
        logicalList,
        logicalList.then((list) => listLibraryPools(serial, ns, list, signal)),
        listTasks(serial, ns, undefined, 100, signal),
      ]);
      if (signal.aborted) return;
      if (
        [logical, tasks].some(
          (page) =>
            page.namespace !== ns || page.library_serial !== serial || !Array.isArray(page.items),
        )
      ) {
        throw new Error('查询结果与目标带库不一致');
      }
      setReview({
        logical: logical.items.map((item) => item.name || item.id),
        pools: pools.items.map((item) => item.name || item.id),
        morePools: pools.truncated,
        tasks: tasks.items
          .filter((t) => t.status === 'queued' || t.status === 'running')
          .map((t) =>
            [getTaskKindLabel(getTaskKind(t)), extractTaskTarget(t), TASK_STATUS_LABELS[t.status]].join(
              ' · ',
            ),
          ),
        moreTasks: !!tasks.next,
      });
    }
    void check().catch((err) => {
      if (!signal.aborted) setError(formatUserFacingError(err));
    });
    return () => controller.abort();
  }, [library, serial, resolveNamespace, retry, pending, details]);
  const blocked =
    !!review &&
    !!(
      review.logical.length ||
      review.pools.length ||
      review.tasks.length ||
      review.morePools ||
      review.moreTasks
    );
  const canRemove =
    (mutation.uncertain || pending || (!!review && !error && !blocked)) &&
    !!library.membership_revision &&
    !readOnly &&
    typed.trim() === serial;
  return (
    <Drawer
      open
      title={details ? '待接入带库详情' : '移除管理'}
      width={650}
      onClose={mutation.busy ? undefined : onClose}
      closable={!mutation.busy}
      footer={
        <Space style={{ display: 'flex', justifyContent: 'flex-end' }}>
          <Button disabled={mutation.busy} onClick={onClose}>
            {details ? '关闭' : '取消'}
          </Button>
          {!details && (
            <Button
              type="primary"
              danger
              loading={mutation.busy}
              disabled={!canRemove}
              onClick={() => {
                if (canRemove) void mutation.submit(library, false, onRemove);
              }}
            >
              {readOnly ? '只读模式，无法移除' : mutation.uncertain ? '重试原请求' : '确认移除管理'}
            </Button>
          )}
        </Space>
      }
    >
      <Space direction="vertical" size={18} style={{ width: '100%' }}>
        {!details && (
          <Alert
            type="warning"
            showIcon
            message="移除后，平台将停止管理这座物理带库"
            description="移除管理不会删除目录或擦除磁带，也不会执行整库交还、退带或介质移动。"
          />
        )}
        <LibraryIdentity library={library} />
        {details ? (
          <Tag color="blue">已登记，等待服务接入并核验驱动器</Tag>
        ) : (
          <>
            {pending ? (
              <Tag>尚未接入，无业务资源</Tag>
            ) : (
              <>
                {' '}
                <Typography.Title level={5}>关联资源与任务</Typography.Title>
                {error ? (
                  <Alert
                    type="error"
                    showIcon
                    message="无法核对全部依赖，暂不可移除"
                    description={error}
                    action={
                      <Button size="small" onClick={() => setRetry((n) => n + 1)}>
                        重试
                      </Button>
                    }
                  />
                ) : !review && !pending ? (
                  <Spin tip="正在查询关联资源">
                    <div style={{ height: 90 }} />
                  </Spin>
                ) : (
                  <Descriptions bordered size="small" column={2}>
                    <Descriptions.Item label="逻辑带库">
                      <RelatedItems items={review?.logical} />
                    </Descriptions.Item>
                    <Descriptions.Item label="普通磁带池">
                      <RelatedItems items={review?.pools} more={review?.morePools} />
                    </Descriptions.Item>
                    <Descriptions.Item label="库存磁带">
                      {library.num_of_volumes ?? '—'}
                    </Descriptions.Item>
                    <Descriptions.Item label="排队或运行中的任务">
                      <RelatedItems items={review?.tasks} more={review?.moreTasks} />
                    </Descriptions.Item>
                  </Descriptions>
                )}
              </>
            )}
            {review && blocked && (
              <Alert
                type="warning"
                showIcon
                message="请先核对关联资源和未结束的任务"
                description={[
                  review.logical.length > 0 && '仍有关联逻辑带库',
                  review.pools.length > 0 && '仍有关联磁带池',
                  review.tasks.length > 0 && '存在未结束的任务',
                  (review.moreTasks || review.morePools) && '列表未全部加载，无法确认所有依赖',
                ]
                  .filter(Boolean)
                  .join('，')}
              />
            )}
            {mutation.failure && <Alert type="error" showIcon message={mutation.failure} />}
            {!readOnly && library.membership_revision ? (
              <>
                <Typography.Text>
                  输入设备序列号 <MonoText>{serial}</MonoText> 确认移除管理。
                </Typography.Text>
                <Input
                  aria-label="确认移除的设备序列号"
                  autoComplete="off"
                  value={typed}
                  onChange={(e) => setTyped(e.target.value)}
                />
              </>
            ) : (
              <Alert
                type="info"
                showIcon
                message={
                  readOnly
                    ? '只读模式，仅可核对移除条件'
                    : '未获取到纳管版本，请确认服务已升级并刷新列表。'
                }
              />
            )}
          </>
        )}
      </Space>
    </Drawer>
  );
}
