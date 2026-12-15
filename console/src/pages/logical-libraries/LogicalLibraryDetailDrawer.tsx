import React from 'react';
import {
  Alert,
  Button,
  Descriptions,
  Divider,
  Drawer,
  Empty,
  Space,
  Spin,
  Tag,
  Typography,
} from 'antd';
import { MonoText } from '@/components/MonoText';
import { StatusPill } from '@/components/StatusPill';
import type {
  LogicalLibraryDetailResponse,
  LogicalLibraryRecord,
} from '@/services/logicalLibrariesApi';

export interface LogicalLibraryDetailDrawerProps {
  open: boolean;
  librarySerial: string;
  namespace: string;
  record: LogicalLibraryRecord | null;
  detail: LogicalLibraryDetailResponse | null;
  loading: boolean;
  error: string | null;
  isReadOnly?: boolean;
  onClose: () => void;
  onEdit: (record: LogicalLibraryRecord) => void;
  onDelete: (record: LogicalLibraryRecord) => void;
  onLookupReceipt: (record: LogicalLibraryRecord) => void;
}

function renderSlotTags(slots: number[], emptyText: string) {
  if (slots.length === 0) {
    return <Typography.Text type="secondary">{emptyText}</Typography.Text>;
  }
  return (
    <Space size={[6, 6]} wrap>
      {slots.map((slot) => (
        <Tag key={slot}>
          <MonoText>{String(slot)}</MonoText>
        </Tag>
      ))}
    </Space>
  );
}

export const LogicalLibraryDetailDrawer: React.FC<LogicalLibraryDetailDrawerProps> = ({
  open,
  librarySerial,
  namespace,
  record,
  detail,
  loading,
  error,
  isReadOnly = false,
  onClose,
  onEdit,
  onDelete,
  onLookupReceipt,
}) => {
  const active = detail?.logical_library ?? record;
  const inventory = detail?.inventory ?? null;
  const reconciliation = detail?.reconciliation ?? active?.reconciliation ?? null;

  const invOwner = inventory && typeof inventory.owner === 'number' ? inventory.owner : null;
  const invRound = inventory && typeof inventory.round === 'number' ? inventory.round : null;
  const invObservedAt =
    inventory && typeof inventory.observed_at === 'string' ? inventory.observed_at : null;

  return (
    <Drawer
      title="逻辑带库详情"
      width={620}
      open={open}
      onClose={onClose}
      destroyOnHidden
      extra={
        active ? (
          <Space size={8}>
            <Button size="small" onClick={() => onLookupReceipt(active)}>
              查询回执
            </Button>
            <Button
              size="small"
              type="primary"
              ghost
              disabled={isReadOnly}
              onClick={() => onEdit(active)}
            >
              编辑
            </Button>
            <Button
              size="small"
              danger
              disabled={isReadOnly}
              onClick={() => onDelete(active)}
            >
              删除
            </Button>
          </Space>
        ) : null
      }
    >
      {error && (
        <Alert
          type="error"
          showIcon
          message="加载逻辑带库详情失败"
          description={error}
          style={{ marginBottom: 16 }}
        />
      )}

      <Spin spinning={loading}>
        {!active ? (
          <Empty description="未选择逻辑带库" />
        ) : (
          <Space direction="vertical" size={16} style={{ width: '100%' }}>
            <Descriptions bordered size="small" column={1} title="基础配置">
              <Descriptions.Item label="逻辑带库名称">
                <Typography.Text strong>{active.name}</Typography.Text>
              </Descriptions.Item>
              <Descriptions.Item label="逻辑带库 ID">
                <MonoText copyable>{active.id}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="当前修订号 (revision)">
                <Tag color="blue">
                  <MonoText>{String(active.revision)}</MonoText>
                </Tag>
              </Descriptions.Item>
              <Descriptions.Item label="所属物理带库">
                <MonoText>{librarySerial}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="目录命名空间">
                <MonoText copyable>{namespace}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="对账状态">
                {reconciliation ? (
                  <StatusPill tone="warning">存在对账信息</StatusPill>
                ) : (
                  <StatusPill tone="ok">正常</StatusPill>
                )}
              </Descriptions.Item>
            </Descriptions>

            <Divider style={{ margin: '4px 0' }} />

            <div>
              <Typography.Title level={5} style={{ marginTop: 0, marginBottom: 8 }}>
                已分配驱动器（{active.resources.drives.length}）
              </Typography.Title>
              {active.resources.drives.length === 0 ? (
                <Typography.Text type="secondary">未分配驱动器</Typography.Text>
              ) : (
                <Space size={[6, 6]} wrap>
                  {active.resources.drives.map((serial) => (
                    <Tag key={serial} color="geekblue">
                      <MonoText>{serial}</MonoText>
                    </Tag>
                  ))}
                </Space>
              )}
            </div>

            <div>
              <Typography.Title level={5} style={{ marginTop: 0, marginBottom: 8 }}>
                已分配存储槽（{active.resources.storage_slots.length}）
              </Typography.Title>
              {renderSlotTags(active.resources.storage_slots, '未分配存储槽')}
            </div>

            <div>
              <Typography.Title level={5} style={{ marginTop: 0, marginBottom: 8 }}>
                已分配 I/E 槽（{active.resources.ie_slots.length}）
              </Typography.Title>
              {renderSlotTags(active.resources.ie_slots, '未分配 I/E 槽')}
            </div>

            <Divider style={{ margin: '4px 0' }} />

            <div>
              <Typography.Title level={5} style={{ marginTop: 0, marginBottom: 8 }}>
                库存观测信息
              </Typography.Title>
              {inventory ? (
                <Space direction="vertical" size={8} style={{ width: '100%' }}>
                  <Descriptions bordered size="small" column={1}>
                    <Descriptions.Item label="观测时间">
                      <MonoText>{invObservedAt ?? '-'}</MonoText>
                    </Descriptions.Item>
                    <Descriptions.Item label="观测节点 (owner)">
                      {invOwner !== null ? `Node ${invOwner}` : '-'}
                    </Descriptions.Item>
                    <Descriptions.Item label="观测轮次 (round)">
                      <MonoText>{invRound !== null ? String(invRound) : '-'}</MonoText>
                    </Descriptions.Item>
                  </Descriptions>
                </Space>
              ) : (
                <Typography.Text type="secondary">当前无可用库存观测</Typography.Text>
              )}
            </div>

            {reconciliation && (
              <div>
                <Typography.Title level={5} style={{ marginTop: 0, marginBottom: 8 }}>
                  对账详情
                </Typography.Title>
                <pre
                  style={{
                    margin: 0,
                    padding: 12,
                    background: '#f7f9fc',
                    borderRadius: 6,
                    border: '1px solid #e0e7ef',
                    fontSize: 12,
                    overflow: 'auto',
                  }}
                >
                  {JSON.stringify(reconciliation, null, 2)}
                </pre>
              </div>
            )}
          </Space>
        )}
      </Spin>
    </Drawer>
  );
};
