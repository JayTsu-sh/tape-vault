import ReadOnlyPools from './ReadOnlyPools';
import { isReadOnlyConsole } from '@/services/http';
import React, { useState } from 'react';
import { PlusOutlined } from '@ant-design/icons';
import {
  Alert,
  Button,
  Card,
  Empty,
  Input,
  Modal,
  Popconfirm,
  Radio,
  Select,
  Space,
  Table,
  Tag,
  Tooltip,
  Typography,
} from 'antd';
import { mockMode } from '@/services/mockMode';
import { useLibraryContext } from '@/context/LibraryContext';
import { capacity, poolCapacity, useDrafts } from '../media-groups/drafts';
import type { Plan } from '../media-groups/drafts';

export default function StoragePools() {
  return isReadOnlyConsole() ? <ReadOnlyPools /> : <EditableStoragePools />;
}

function EditableStoragePools() {
  const { d, save, busy, error } = useDrafts();
  const { navigateWithScope } = useLibraryContext();
  const [creating, create] = useState(false);
  const [name, edit] = useState('');
  const [copies, choose] = useState<string[]>(['']);
  if (error) return <Alert type="error" message={error} />;
  const duplicate = d.pools.some((p) => p.name === name.trim());
  const held = new Set(d.pools.flatMap((p) => p.groups));
  const free = d.groups.filter((g) => !held.has(g.name));
  const draft = { name: name.trim(), groups: copies };
  const incomplete =
    new Set(copies).size !== copies.length ||
    draft.groups.some((id) => !free.some((g) => g.name === id));
  const display = (p: Plan) => poolCapacity(p, d.groups);
  return (
    <>
      <div className="tv-page-card tv-page-header">
        <div className="tv-page-header__row">
          <div className="tv-page-header__left">
            <Typography.Title level={4} className="tv-page-header__title">
              存储池
            </Typography.Title>
          </div>
          <div className="tv-page-header__actions">
            <Button
              type="primary"
              disabled={busy}
              icon={<PlusOutlined />}
              onClick={() => {
                create(true);
                edit('');
                choose(['']);
              }}
            >
              新建存储池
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
            message="存储池接口尚未接入，草稿仅保存在当前浏览器。"
          />
        )}
        <Table<Plan>
          rowKey="name"
          loading={busy}
          dataSource={d.pools}
          locale={{ emptyText: <Empty description="暂无存储池" /> }}
          columns={[
            { title: '存储池', dataIndex: 'name' },
            { title: '副本数', render: (_, p) => p.groups.length },
            {
              title: '介质组',
              render: (_, p) => (
                <Space direction="vertical">
                  {p.groups.map((row, i) => (
                    <div key={i}>
                      {p.groups.length > 1 && (
                        <Typography.Text type="secondary">副本 {i + 1}　</Typography.Text>
                      )}
                      <Tag>{row}</Tag>
                    </div>
                  ))}
                </Space>
              ),
            },
            { title: '原始容量', render: (_, p) => display(p).raw },
            { title: '预计可用容量', render: (_, p) => display(p).usable },
            {
              title: '操作',
              render: (_, p) => (
                <Tooltip title={p.bound ? '仍有已分配磁带，暂不可删除' : undefined}>
                  <Popconfirm
                    title="删除存储池并保留介质组？"
                    disabled={p.bound || busy}
                    onConfirm={() => save({ ...d, pools: d.pools.filter((v) => v !== p) })}
                  >
                    <Button type="link" danger disabled={p.bound || busy}>
                      删除
                    </Button>
                  </Popconfirm>
                </Tooltip>
              ),
            },
          ]}
        />
        <Typography.Text type="secondary">
          原始容量为所有介质组容量之和。预计可用容量取各副本容量的最小值。
        </Typography.Text>
      </Card>
      <Modal
        title="新建存储池"
        width={640}
        open={creating}
        onCancel={() => create(false)}
        okText={mockMode ? '创建存储池' : '保存本地草稿'}
        confirmLoading={busy}
        okButtonProps={{ disabled: !draft.name || duplicate || incomplete || busy }}
        onOk={async () => {
          if (await save({ ...d, pools: [...d.pools, draft] })) create(false);
        }}
      >
        <Space direction="vertical" size={16} style={{ width: '100%' }}>
          <Input
            aria-label="存储池名称"
            placeholder="输入存储池名称"
            maxLength={80}
            value={name}
            onChange={(e) => edit(e.target.value)}
          />
          {duplicate && <Alert message="存储池名称重复" type="error" />}
          <Space>
            <b>副本数</b>
            <Radio.Group
              optionType="button"
              buttonStyle="solid"
              value={copies.length}
              options={[1, 2, 3].map((n) => ({ label: String(n), value: n }))}
              onChange={(e) =>
                choose(Array.from({ length: e.target.value }, (_, i) => copies[i] ?? ''))
              }
            />
          </Space>
          <Typography.Text type="secondary">
            创建后副本数固定。每个副本选择一个不同的介质组，可跨带库。
          </Typography.Text>
          {copies.map((row, i) => (
            <div key={i}>
              <div style={{ display: 'flex', justifyContent: 'space-between', marginBottom: 6 }}>
                <b>副本 {i + 1}</b>
              </div>
              <Select
                allowClear
                style={{ width: '100%' }}
                aria-label={`副本 ${i + 1} 介质组`}
                placeholder="选择一个介质组"
                value={row || undefined}
                onChange={(id) => choose(copies.map((prev, k) => (i === k ? (id ?? '') : prev)))}
                options={free.map((g) => ({
                  value: g.name,
                  label: g.name + ' · ' + capacity(g.tapes),
                  disabled: row !== g.name && draft.groups.includes(g.name),
                }))}
              />
            </div>
          ))}
          {free.length < copies.length && (
            <Alert
              type="warning"
              message="可分配介质组不足"
              action={
                <Button onClick={() => navigateWithScope('/media-groups')}>前往介质组</Button>
              }
            />
          )}
          {!incomplete && (
            <Alert
              type="info"
              message={`原始容量 ${display(draft).raw}　预计可用容量 ${display(draft).usable}`}
            />
          )}
        </Space>
      </Modal>
    </>
  );
}
