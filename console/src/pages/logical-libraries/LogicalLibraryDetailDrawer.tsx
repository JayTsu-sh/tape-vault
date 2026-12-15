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
import { formatDisplayTime } from '@/components/PageHeaderBar';
import { StatusPill } from '@/components/StatusPill';
import { useLibraryContext } from '@/context/LibraryContext';
import {
  extractConflictSummary,
  getLogicalLibraryPoolCount,
  resolveInventoryCollectedAt,
} from '@/services/logicalLibrariesApi';
import type {
  LogicalLibraryDetailResponse,
  LogicalLibraryRecord,
  LogicalLibraryResources,
} from '@/services/logicalLibrariesApi';

export interface LogicalLibraryDetailDrawerProps {
  open: boolean;
  librarySerial: string;
  libraryDisplayName?: string;
  record: LogicalLibraryRecord | null;
  detail: LogicalLibraryDetailResponse | null;
  unallocatedResources?: LogicalLibraryResources | null;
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

function renderDriveTags(drives: string[], emptyText: string, color?: string) {
  if (drives.length === 0) {
    return <Typography.Text type="secondary">{emptyText}</Typography.Text>;
  }
  return (
    <Space size={[6, 6]} wrap>
      {drives.map((serial) => (
        <Tag key={serial} color={color}>
          <MonoText>{serial}</MonoText>
        </Tag>
      ))}
    </Space>
  );
}

export const LogicalLibraryDetailDrawer: React.FC<LogicalLibraryDetailDrawerProps> = ({
  open,
  librarySerial,
  libraryDisplayName,
  record,
  detail,
  unallocatedResources,
  loading,
  error,
  isReadOnly = false,
  onClose,
  onEdit,
  onDelete,
  onLookupReceipt,
}) => {
  const { openSharedIeDrawer } = useLibraryContext();

  const active = detail?.logical_library ?? record;
  const effectiveUnallocated = detail?.unallocated_resources ?? unallocatedResources ?? null;
  const conflictSummary = active ? extractConflictSummary(active) : null;
  const poolCount = active ? getLogicalLibraryPoolCount(active) : null;
  const observedAt = resolveInventoryCollectedAt(detail ?? null, null);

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
            <Descriptions bordered size="small" column={1} title="基本信息">
              <Descriptions.Item label="逻辑带库名称">
                <Typography.Text strong>{active.name}</Typography.Text>
              </Descriptions.Item>
              <Descriptions.Item label="逻辑带库 ID">
                <MonoText copyable>{active.id}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="所属物理带库">
                <Space size={6}>
                  <span>{libraryDisplayName || librarySerial}</span>
                  {libraryDisplayName && libraryDisplayName !== librarySerial && (
                    <MonoText>({librarySerial})</MonoText>
                  )}
                </Space>
              </Descriptions.Item>
              <Descriptions.Item label="修订号">
                <Tag color="blue">
                  <MonoText>{String(active.revision)}</MonoText>
                </Tag>
              </Descriptions.Item>
              <Descriptions.Item label="普通磁带池数">
                {poolCount !== null ? String(poolCount) : '—'}
              </Descriptions.Item>
              <Descriptions.Item label="资源冲突说明">
                {conflictSummary ? (
                  <StatusPill tone="warning">{conflictSummary}</StatusPill>
                ) : (
                  <StatusPill tone="ok">无冲突</StatusPill>
                )}
              </Descriptions.Item>
              <Descriptions.Item label="库存采集时间">
                <MonoText>{observedAt ? formatDisplayTime(observedAt) : '—'}</MonoText>
              </Descriptions.Item>
            </Descriptions>

            <Divider style={{ margin: '4px 0' }} />

            <div>
              <Typography.Title level={5} style={{ marginTop: 0, marginBottom: 8 }}>
                已分配驱动器（{active.resources.drives.length}）
              </Typography.Title>
              {renderDriveTags(active.resources.drives, '未分配驱动器', 'geekblue')}
            </div>

            <div>
              <Typography.Title level={5} style={{ marginTop: 0, marginBottom: 8 }}>
                已分配存储槽（{active.resources.storage_slots.length}）
              </Typography.Title>
              {renderSlotTags(active.resources.storage_slots, '未分配存储槽')}
            </div>

            <Divider style={{ margin: '4px 0' }} />

            <div>
              <Typography.Title level={5} style={{ marginTop: 0, marginBottom: 8 }}>
                本物理库未分配驱动器（
                {effectiveUnallocated ? effectiveUnallocated.drives.length : '—'}）
              </Typography.Title>
              {effectiveUnallocated ? (
                renderDriveTags(effectiveUnallocated.drives, '暂无未分配驱动器')
              ) : (
                <Typography.Text type="secondary">暂无可用库存数据</Typography.Text>
              )}
            </div>

            <div>
              <Typography.Title level={5} style={{ marginTop: 0, marginBottom: 8 }}>
                本物理库未分配存储槽（
                {effectiveUnallocated ? effectiveUnallocated.storage_slots.length : '—'}）
              </Typography.Title>
              {effectiveUnallocated ? (
                renderSlotTags(effectiveUnallocated.storage_slots, '暂无未分配存储槽')
              ) : (
                <Typography.Text type="secondary">暂无可用库存数据</Typography.Text>
              )}
            </div>

            <Alert
              type="info"
              showIcon
              message="共享进出口说明"
              description={
                <Space direction="vertical" size={6}>
                  <span>进出口由本物理带库内的所有逻辑带库共用，无需分配。</span>
                  <Button
                    type="link"
                    size="small"
                    style={{ padding: 0, height: 'auto' }}
                    onClick={() =>
                      openSharedIeDrawer(librarySerial, {
                        label: '返回逻辑带库详情',
                        source: 'logical-library-detail',
                      })
                    }
                  >
                    查看共享进出口
                  </Button>
                </Space>
              }
            />
          </Space>
        )}
      </Spin>
    </Drawer>
  );
};
