import { isReadOnlyConsole } from '@/services/http';
import { mockMode } from '@/services/mockMode';
import React, { useState, useEffect, useRef } from 'react';
import {
  Alert,
  Button,
  Card,
  Descriptions,
  Empty,
  Input,
  Popconfirm,
  Select,
  Space,
  Steps,
  Table,
  Tag,
  Typography,
  Segmented,
  Spin,
} from 'antd';
import { PlusOutlined, SearchOutlined, CloseOutlined } from '@ant-design/icons';
import { useLibraryContext } from '@/context/LibraryContext';
import { getLibraryDisplayName } from '@/services/librariesApi';
import { formatUserFacingError } from '@/services/http';
import Grid from '../library-manage/Grid';
import { useSnapshot, candidates, readScope } from '../library-manage/inventory';
import type { Cell, Snapshot } from '../library-manage/inventory';
import styles from '../library-manage/style.less';

import { useDrafts, capacity, types } from './drafts';
import type { Group } from './drafts';

function matchesSelection(old: Cell, current: Cell | undefined) {
  return current && !current.reason && current.barcode === old.barcode &&
    current.address === old.address && (current.volume ?? null) === (old.volume ?? null);
}

function Pick({
  snapshot,
  id,
  namespace,
  selected,
  change,
  taken,
}: {
  snapshot: Snapshot;
  id: string;
  namespace: string;
  selected: Cell[];
  change: (s: Cell[]) => void;
  taken: Set<string>;
}) {
  const [slots, set] = useState<Cell[]>(),
    [error, fail] = useState(''),
    [q, search] = useState(''),
    [mode, view] = useState('拓扑视图');
  useEffect(() => {
    const c = new AbortController();
    void candidates(snapshot, id, namespace, c.signal)
      .then((s) => {
        if (!c.signal.aborted) set(s);
      })
      .catch((e) => {
        if (!c.signal.aborted) fail(formatUserFacingError(e));
      });
    return () => c.abort();
  }, [snapshot, id, namespace]);
  if (error) return <Alert type="warning" message={error} />;
  if (!slots) return <Spin />;
  const cells = slots.map((c) =>
    c.barcode && taken.has(c.barcode) ? { ...c, reason: '已加入介质组' } : c,
  );
  const invalid = selected.filter((old) => !matchesSelection(old, cells.find((cell) => cell.barcode === old.barcode)));
  const shown = cells.filter((c) =>
    [c.media, c.label, c.barcode].some((v) => v?.toLowerCase().includes(q.toLowerCase().trim())),
  );
  const available = shown.filter((c) => c.barcode && !c.reason);
  const chosen = selected.map((c) => c.barcode!);
  const toggle = (c: Cell) => {
    if (c.barcode && !c.reason)
      change(
        chosen.includes(c.barcode)
          ? selected.filter((t) => t.barcode !== c.barcode)
          : [...selected, c],
      );
  };
  return (
    <div className={styles.pick}>
      {!!invalid.length && <Alert type="warning"
        message={`以下磁带位置、卷身份或归属已变化：${invalid.map((cell) => cell.barcode).join('、')}`}
        action={<Button onClick={() => change(selected.filter((cell) => !invalid.includes(cell)))}>移除失效选择</Button>}
      />}
      <Card
        size="small"
        title="存储槽位"
        extra={
          <Segmented
            value={mode}
            options={['拓扑视图', '列表视图']}
            onChange={(v) => view(String(v))}
          />
        }
      >
        <Space wrap style={{ marginBottom: 14 }}>
          <Input
            allowClear
            prefix={<SearchOutlined />}
            placeholder="搜索条码、编号或类型"
            value={q}
            onChange={(e) => search(e.target.value)}
          />
          <Button
            disabled={!available.length}
            onClick={() =>
              change([...selected, ...available.filter((t) => !chosen.includes(t.barcode!))])
            }
          >
            全选可用磁带（{available.length}）
          </Button>
        </Space>
        {mode === '拓扑视图' ? (
          shown.length ? (
            <Grid cells={shown} selected={chosen} click={toggle} pick />
          ) : (
            <Empty description="没有匹配的槽位" />
          )
        ) : (
          <Table<Cell>
            size="small"
            rowKey="address"
            dataSource={shown}
            pagination={{ pageSize: 10, hideOnSinglePage: true }}
            columns={[
              { title: '槽位', dataIndex: 'label' },
              { title: '条码', render: (_, c) => c.barcode || '—' },
              { title: '类型', dataIndex: 'media' },
              {
                title: '状态',
                render: (_, c) =>
                  c.reason ||
                  (!c.barcode ? (
                    c.status
                  ) : (
                    <Button size="small" onClick={() => toggle(c)}>
                      {chosen.includes(c.barcode) ? '取消选择' : '选择'}
                    </Button>
                  )),
              },
            ]}
          />
        )}
      </Card>
      <Card
        title={'已选 ' + selected.length + ' 盘'}
        size="small"
        extra={
          <Button type="link" onClick={() => change([])}>
            清空
          </Button>
        }
      >
        {selected.length ? (
          <>
            <p>{types(selected)}</p>
            <p>{capacity(selected)}</p>
            <div style={{ maxHeight: 345, overflow: 'auto' }}>
              {selected.map((c) => (
                <div
                  key={c.barcode}
                  style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between' }}
                >
                  {c.barcode}
                  <Button
                    type="text"
                    aria-label={'移除 ' + c.barcode}
                    icon={<CloseOutlined />}
                    onClick={() => toggle(c)}
                  />
                </div>
              ))}
            </div>
          </>
        ) : (
          <Typography.Text type="secondary">点击可用磁带加入，可混选不同代际。</Typography.Text>
        )}
      </Card>
    </div>
  );
}

function Wizard({
  groups,
  done,
  cancel,
}: {
  groups: Group[];
  done: (g: Group) => void;
  cancel: () => void;
}) {
  const { libraries } = useLibraryContext();
  const [step, go] = useState(0),
    [name, edit] = useState(''),
    [serial, choose] = useState(''),
    [logical, scope] = useState(''),
    [selected, change] = useState<Cell[]>([]);
  const lib = libraries.find((l) => l.library_serial === serial);
  const { data, error, reload } = useSnapshot(lib);
  const ll = data?.logical.find((l) => l.id === logical);
  const ready = !!(data && !data.stale && !data.scopeBlock && lib?.namespace && (!data.logical.length || ll));
  const duplicate = groups.some((g) => g.name === name.trim());
  const taken = new Set(
    groups.filter((g) => g.serial === serial && g.namespace === lib?.namespace).flatMap((g) => g.tapes.map((t) => t.barcode!)),
  );
  const [checking, setChecking] = useState(false);
  const [selectionError, setSelectionError] = useState('');
  const verification = useRef<AbortController | null>(null);
  useEffect(() => () => verification.current?.abort(), [serial, logical, lib?.namespace]);
  async function saveSelection() {
    if (!lib?.namespace || checking) return;
    const controller = new AbortController();
    verification.current?.abort();
    verification.current = controller;
    setChecking(true);
    setSelectionError('');
    try {
      const snapshot = await readScope(lib, controller.signal);
      const current = await candidates(snapshot, logical, lib.namespace, controller.signal);
      const verified = selected.map((old) => current.find((cell) => cell.barcode === old.barcode));
      const invalid = selected.filter((old, index) => !matchesSelection(old, verified[index]) || taken.has(old.barcode!));
      if (invalid.length) throw Error('磁带已变化，请返回选带步骤核对：' + invalid.map((cell) => cell.barcode).join('、'));
      if (!controller.signal.aborted) done({
        name: name.trim(), serial, namespace: lib.namespace, previewAt: snapshot.previewAt,
        logicalId: ll?.id, logicalName: ll?.name, tapes: verified as Cell[],
      });
    } catch (error) {
      if (!controller.signal.aborted) {
        setSelectionError(formatUserFacingError(error));
        go(1);
      }
    } finally {
      if (!controller.signal.aborted) setChecking(false);
    }
  }
  const valid =
    ready && !!name.trim() && !duplicate && selected.every((t) => !taken.has(t.barcode!));
  return (
    <Card title="新建介质组" extra={<Tag color="gold">{mockMode ? '模拟环境' : '本地草稿'}</Tag>}>
      {selectionError && <Alert type="warning" message={selectionError} />}
      <Steps
        size="small"
        style={{ maxWidth: 750, margin: '0 auto 28px' }}
        current={step}
        items={['基本信息', '选择磁带', mockMode ? '核对信息' : '核对草稿'].map((title) => ({
          title,
        }))}
      />
      {data?.previewAt && (
        <Alert
          style={{ marginBottom: 16 }}
          type="warning"
          showIcon
          message={
            '库存已过期 · ' +
            new Date(data.previewAt).toLocaleString('zh-CN') +
            ' · 仅可规划本地草稿，成员待核对'
          }
          action={
            step === 0 ? (
              <Button
                onClick={() => {
                  change([]);
                  reload();
                }}
              >
                刷新
              </Button>
            ) : undefined
          }
        />
      )}
      {step === 0 ? (
        <Space
          direction="vertical"
          size={12}
          style={{ display: 'flex', maxWidth: 520, margin: '0 auto' }}
        >
          <b>介质组名称</b>
          <Input
            aria-label="介质组名称"
            placeholder="输入介质组名称"
            maxLength={80}
            value={name}
            onChange={(e) => edit(e.target.value)}
          />
          {duplicate && <Alert type="error" message="介质组名称重复" />}
          <b>物理带库</b>
          <Select
            aria-label="物理带库"
            style={{ width: '100%' }}
            placeholder="选择已纳管的带库"
            value={serial || undefined}
            options={libraries.map((l) => ({
              value: l.library_serial,
              label: getLibraryDisplayName(l),
            }))}
            onChange={(v) => {
              choose(v);
              scope('');
              change([]);
            }}
          />
          {error ? (
            <Alert message={error} type="warning" action={<Button onClick={reload}>重试</Button>} />
          ) : lib && !data ? (
            <Spin />
          ) : data?.scopeBlock ? (
            <Alert type="warning" message={data.scopeBlock} />
          ) : data?.logical.length ? (
            <>
              <b>逻辑带库</b>
              <Select
                aria-label="逻辑带库"
                style={{ width: '100%' }}
                placeholder="选择逻辑带库"
                value={logical || undefined}
                options={data.logical.map((l) => ({ value: l.id, label: l.name }))}
                onChange={(v) => {
                  scope(v);
                  change([]);
                }}
              />
            </>
          ) : data ? (
            <Typography.Text type="secondary">
              未划分逻辑带库，使用当前物理带库的库存。
            </Typography.Text>
          ) : null}
          {data?.stale && <Alert type="warning" message="库存不完整或不可用，请先核对盘点结果" />}
        </Space>
      ) : (
        <>
          <Descriptions
            size="small"
            style={{ marginBottom: 16 }}
            items={[
              { key: 1, label: '介质组', children: name },
              {
                key: 2,
                label: '归属带库',
                children: ll?.name || (lib ? getLibraryDisplayName(lib) : serial),
              },
            ]}
          />
          {!ready ? (
            <Alert type="warning" message="范围发生变化，请返回第一步重新选择" />
          ) : step === 1 ? (
            <Pick
              snapshot={data!}
              id={logical}
              namespace={lib!.namespace!}
              selected={selected}
              change={change}
              taken={taken}
            />
          ) : (
            <>
              <Card
                size="small"
                title={selected.length + ' 盘 · ' + types(selected) + ' · ' + capacity(selected)}
              >
                {selected.map((c) => (
                  <Tag key={c.barcode}>{c.barcode}</Tag>
                ))}
              </Card>
              <Alert
                showIcon
                type="info"
                message={
                  mockMode
                    ? '将创建模拟介质组，展开介质组可查看成员。'
                    : '仅保存到当前浏览器，不占用磁带，不会初始化或移动介质。'
                }
              />
            </>
          )}
        </>
      )}
      <div style={{ display: 'flex', gap: 12, justifyContent: 'end', marginTop: 24 }}>
        <Button onClick={cancel}>取消</Button>
        {step > 0 && <Button disabled={checking} onClick={() => go(step - 1)}>上一步</Button>}
        <Button
          type="primary"
          disabled={!valid || (step !== 0 && !selected.length)}
          loading={checking}
          onClick={() => step === 2 ? void saveSelection() : go(step + 1)}
        >
          {step === 2 ? (mockMode ? '创建介质组' : '保存本地草稿') : '下一步'}
        </Button>
      </div>
    </Card>
  );
}
export default function Groups() {
  return isReadOnlyConsole() ? (
    <Card title="介质组">
      <Empty description="当前真实环境未提供介质组查询接口" />
    </Card>
  ) : (
    <EditableGroups />
  );
}

function EditableGroups() {
  const { d, save, busy, error } = useDrafts();
  const [creating, create] = useState(false);
  const { navigateWithScope, libraries } = useLibraryContext();
  const physicalName = (serial: string) => {
    const lib = libraries.find((l) => l.library_serial === serial);
    return lib ? getLibraryDisplayName(lib) : serial;
  };
  const owner = (g: Group) => d.pools.find((p) => p.groups.includes(g.name));
  if (error) return <Alert type="error" message={error} />;
  if (creating)
    return (
      <Wizard
        groups={d.groups}
        cancel={() => create(false)}
        done={async (g) => {
          if (await save({ ...d, groups: [...d.groups, g] })) create(false);
        }}
      />
    );
  return (
    <>
      <div className="tv-page-card tv-page-header">
        <div className="tv-page-header__row">
          <div className="tv-page-header__left">
            <Typography.Title level={4} className="tv-page-header__title">
              介质组
            </Typography.Title>
          </div>
          <div className="tv-page-header__actions">
            <Button type="primary" disabled={busy} icon={<PlusOutlined />} onClick={() => create(true)}>
              新建介质组
            </Button>
          </div>
        </div>
      </div>
      <Card>
        {!mockMode && (
          <Alert
            type="info"
            showIcon
            style={{ marginBottom: 16 }}
            message="介质组接口尚未接入。选带使用真实库存，草稿仅保存在当前浏览器。"
          />
        )}
        <Table<Group>
          rowKey="name"
          dataSource={d.groups}
          scroll={{ x: 920 }}
          locale={{ emptyText: <Empty description={mockMode ? '暂无介质组' : '暂无介质组草稿'} /> }}
          expandable={{
            expandedRowRender: (g) =>
              g.tapes.map((t) => (
                <Tag key={t.barcode}>
                  {t.barcode} · {t.media}
                </Tag>
              )),
          }}
          columns={[
            {
              title: '介质组',
              render: (_, g) => (
                <Space>
                  <span>{g.name}</span>
                  {g.previewAt && (
                    <Tag title={g.previewAt} color="gold">
                      待核对
                    </Tag>
                  )}
                </Space>
              ),
            },
            {
              title: '归属带库',
              render: (_, g) => (
                <Button
                  type="link"
                  onClick={() =>
                    navigateWithScope('/libraries/' + encodeURIComponent(g.serial) + '/manage', {
                      librarySerial: g.serial,
                    })
                  }
                >
                  {g.logicalName || (g.logicalId ? g.logicalId : physicalName(g.serial))}
                </Button>
              ),
            },

            { title: '磁带', render: (_, g) => types(g.tapes) },
            { title: '容量', render: (_, g) => capacity(g.tapes) },
            {
              title: mockMode ? '存储池' : '存储池草稿',
              render: (_, g) => owner(g)?.name || '未加入',
            },
            {
              title: '操作',
              render: (_, g) => (
                <Popconfirm
                  title={mockMode ? '删除模拟介质组？' : '删除介质组草稿？'}
                  disabled={!!owner(g)}
                  onConfirm={() => save({ ...d, groups: d.groups.filter((x) => x !== g) })}
                >
                  <Button type="link" danger disabled={!!owner(g)}>
                    删除
                  </Button>
                </Popconfirm>
              ),
            },
          ]}
        />
      </Card>
    </>
  );
}
