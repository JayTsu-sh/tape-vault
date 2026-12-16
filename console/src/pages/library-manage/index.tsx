import React, { useState, useEffect } from 'react';
import { Alert, Button, Card, Input, Space, Spin, Tag, Typography, Progress, Empty } from 'antd';
import { LeftOutlined, ReloadOutlined, SearchOutlined } from '@ant-design/icons';
import { useParams } from 'umi';
import { useLibraryContext } from '@/context/LibraryContext';
import { getLibraryDisplayName, resolveInventoryCollectedAt } from '@/services/librariesApi';
import { formatDisplayTime } from '@/components/PageHeaderBar';
import type { LibrarySummary } from '@/services/types';
import { LogicalLibraryFormDrawer } from '../logical-libraries/LogicalLibraryFormDrawer';
import { useTaskTracker } from '@/context/TaskTrackerContext';
import { ResourcePanel } from './ResourcePanel';
import Grid from './Grid';
import { useSnapshot, zones, belongs } from './inventory';
import type { Cell } from './inventory';
import styles from './style.less';

function Topology({ lib }: { lib: LibrarySummary }) {
  const { data, error, reload } = useSnapshot(lib);
  const [scope, filter] = useState(''),
    [search, find] = useState(''),
    [chosen, select] = useState<Cell>(),
    [form, showForm] = useState<'create' | 'edit'>();
  const { isReadOnly } = useLibraryContext();
  const { subscribeTaskTerminal, pendingIntents } = useTaskTracker();
  useEffect(
    () =>
      subscribeTaskTerminal((task) => {
        if (task.library_serial === lib.library_serial) reload();
      }),
    [subscribeTaskTerminal, lib.library_serial, reload],
  );

  if (error)
    return <Alert type="warning" message={error} action={<Button onClick={reload}>重试</Button>} />;
  if (!data)
    return (
      <Spin tip="正在核对带库库存">
        <div style={{ height: 260 }} />
      </Spin>
    );
  const creationBlock = pendingIntents.some(
    (i) => i.librarySerial === lib.library_serial && i.kind === 'logical-library-create',
  )
    ? '逻辑带库创建结果待确认，请在操作跟踪中核对原操作'
    : data.list?.creation_blocked_reason;
  const logical = data.logical.find((l) => l.id === scope);
  const { drives, storage, ie } = zones(data.lib);
  const node = [...drives, ...(storage ?? []), ...(ie ?? [])].find(
    (c) => c.zone === chosen?.zone && c.address === chosen.address,
  );
  const clear = () => {
    select(undefined);
    filter('');
    find('');
  };
  const refresh = () => {
    showForm(undefined);
    clear();
    reload();
  };
  const used = storage?.filter((c) => c.barcode).length;
  const query = search.trim().toUpperCase();
  const area = (title: string, cells?: Cell[]) => {
    const matches = cells?.filter(
      (c) =>
        !query ||
        [c.label, c.barcode, String(c.address)].some((v) => v?.toUpperCase().includes(query)),
    );
    return (
      <Card
        size="small"
        title={title}
        extra={
          <Typography.Text type="secondary">
            {matches?.length ?? '—'} / {cells?.length ?? '—'}
          </Typography.Text>
        }
      >
        {!matches ? (
          <Alert message="未提供完整的槽位布局" />
        ) : !matches.length ? (
          <Typography.Text type="secondary">
            {query ? '没有匹配的资源' : '暂无资源'}
          </Typography.Text>
        ) : (
          <Grid
            cells={matches}
            selected={node ? [node.zone + node.address] : []}
            click={select}
            highlight={logical ? (c) => belongs(c, logical) : undefined}
          />
        )}
      </Card>
    );
  };
  return (
    <>
      <div className={styles.toolbar}>
        <Typography.Title level={5} style={{ margin: 0 }}>
          拓扑视图
        </Typography.Title>
        <Input
          allowClear
          style={{ maxWidth: 315 }}
          placeholder="搜索条码、驱动器或槽位"
          prefix={<SearchOutlined />}
          value={search}
          onChange={(e) => find(e.target.value)}
        />
        <Typography.Text type="secondary">
          库存采集于 {formatDisplayTime(resolveInventoryCollectedAt(data.lib))}
        </Typography.Text>
        {(data.stale || data.previewAt) && <Tag color="orange">库存已过期</Tag>}
        <Button
          style={{ marginLeft: 'auto' }}
          icon={<ReloadOutlined />}
          onClick={() => {
            select(undefined);
            filter('');
            reload();
          }}
        >
          刷新
        </Button>
      </div>
      {data.scopeBlock && <Alert type="warning" message={data.scopeBlock} />}
      <div className={styles.wrap}>
        <div className={styles.rail}>
          <Card size="small" title="带库摘要">
            <div className={styles.summary}>
              <div className={styles.numbers}>
                {(
                  [
                    ['逻辑带库', data.logical.length],
                    ['在库磁带', data.lib.num_of_volumes ?? '—'],
                    ['驱动器', data.lib.num_of_drives ?? (data.lib.inventory?.drives ? drives.length : '—')],
                    ['运维槽位', ie?.length ?? '—'],
                  ] as const
                ).map(([k, n]) => (
                  <div key={k}>
                    <span>{k}</span>
                    <b>{n}</b>
                  </div>
                ))}
              </div>
              <div>
                存储槽位　<b>{storage?.length ?? '—'}</b>
              </div>
              <Progress
                showInfo={false}
                percent={storage?.length ? (100 * (used ?? 0)) / storage.length : 0}
              />
              <Typography.Text type="secondary">
                已占用 {used ?? '—'} · 空闲{' '}
                {storage?.filter((c) => c.status === '空闲').length ?? '—'}
              </Typography.Text>
            </div>
          </Card>
          <Card
            size="small"
            title="逻辑带库"
            extra={
              <Button
                type="link"
                size="small"
                disabled={
                  isReadOnly || data.stale || !!data.previewAt || !data.list || !!creationBlock
                }
                onClick={() => showForm('create')}
              >
                新建
              </Button>
            }
          >
            {creationBlock && (
              <Alert type="warning" message={creationBlock} style={{ marginBottom: 10 }} />
            )}
            <button className={styles.scope} aria-pressed={!logical} onClick={clear}>
              全部资源
            </button>
            {data.logical.map((l) => (
              <button
                key={l.id}
                className={styles.scope}
                aria-pressed={scope === l.id}
                onClick={() => {
                  select(undefined);
                  find('');
                  filter(l.id);
                }}
              >
                <strong>{l.name}</strong>
                <small>
                  {l.resources.drives.length} 台驱动器 · {l.resources.storage_slots.length} 个存储槽
                </small>
              </button>
            ))}
            <Typography.Text type="secondary">
              {data.logical.length
                ? '选中后高亮所属资源。未分配的槽位和驱动器须先加入逻辑带库。运维槽位由所有逻辑带库共用。'
                : '当前物理带库尚未划分逻辑带库。'}
            </Typography.Text>
          </Card>
        </div>
        <Space direction="vertical" style={{ width: '100%' }} size={14}>
          {area('驱动器舱', drives)}
          {area('存储槽位', storage)}
          {area('运维槽位', ie)}
        </Space>
        <ResourcePanel
          key={scope + ':' + node?.zone + ':' + node?.address + ':' + node?.barcode}
          snapshot={data}
          node={node}
          logical={logical}
          edit={() => showForm('edit')}
          reload={refresh}
          deleted={refresh}
          drives={drives}
          storage={storage ?? []}
          ie={ie ?? []}
        />
        {form && lib.namespace && (
          <LogicalLibraryFormDrawer
            open
            mode={form}
            availableTargets={[
              {
                librarySerial: lib.library_serial,
                libraryName: getLibraryDisplayName(lib),
                namespace: lib.namespace,
                listData: data.list ?? null,
                librarySummary: lib,
              },
            ]}
            initialLibrarySerial={lib.library_serial}
            editingRecord={form === 'edit' ? (logical ?? null) : null}
            onClose={() => showForm(undefined)}
            onSuccess={refresh}
            onConflictRefresh={refresh}
          />
        )}
      </div>
    </>
  );
}

export default function Manage() {
  const { serial } = useParams<{ serial: string }>();
  const { libraries, loading, selectedLibrarySerial, selectLibrary, navigateWithScope } =
    useLibraryContext();
  const lib = libraries.find((l) => l.library_serial === serial);

  useEffect(() => {
    if (lib && selectedLibrarySerial !== lib.library_serial) selectLibrary(lib.library_serial);
  }, [lib, selectedLibrarySerial, selectLibrary]);
  return (
    <>
      <Button
        type="link"
        style={{ paddingLeft: 0 }}
        icon={<LeftOutlined />}
        onClick={() => navigateWithScope('/libraries', { librarySerial: '' })}
      >
        返回带库列表
      </Button>
      {!lib ? (
        loading ? (
          <Spin />
        ) : (
          <Empty description="未找到该带库或带库尚未接入" />
        )
      ) : selectedLibrarySerial !== serial ? (
        <Spin />
      ) : (
        <>
          <div className={styles.heroHeader}>
            <div className={styles.heroTitleRow}>
              <Typography.Title level={4} className="tv-page-header__title">
                {getLibraryDisplayName(lib)}
              </Typography.Title>
              {lib.model && <Tag>{lib.model}</Tag>}
              <Tag className="tv-mono" style={{ marginInlineEnd: 0 }}>
                {serial}
              </Tag>
            </div>
          </div>
          <Topology key={lib.library_serial} lib={lib} />
        </>
      )}
    </>
  );
}
