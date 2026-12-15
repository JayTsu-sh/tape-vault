import React from 'react';
import { Alert, Descriptions, Divider, Drawer, Space, Spin, Table, Tag, Typography } from 'antd';
import type { ColumnsType } from 'antd/es/table';
import { MonoText } from '@/components/MonoText';
import { StatusPill } from '@/components/StatusPill';
import type { StatusPillTone } from '@/components/StatusPill';
import type { PoolCapacityStats, PoolRecord, PoolTapeSummaryItem } from '@/services/poolsApi';
import { formatCapacityDisplay } from '@/services/tapesApi';
import type { CapacityUnit } from '@/services/tapesApi';
import type { ManagementTask } from '@/services/tasksApi';

export interface PoolDetailDrawerProps {
  open: boolean;
  pool: PoolRecord | null;
  libraryDisplayName?: string;
  logicalLibraryLabel: string;
  capacityStats?: PoolCapacityStats | null;
  unit: CapacityUnit;
  loading: boolean;
  error: string | null;
  tapes: PoolTapeSummaryItem[];
  tapesLoading: boolean;
  tapesError: string | null;
  relatedTasks: ManagementTask[];
  onClose: () => void;
}

function getTaskTone(status: string): StatusPillTone {
  switch (status) {
    case 'succeeded':
      return 'ok';
    case 'running':
      return 'warning';
    case 'failed':
      return 'error';
    default:
      return 'neutral';
  }
}

function getTaskStatusLabel(status: string): string {
  switch (status) {
    case 'queued':
      return '排队中';
    case 'running':
      return '执行中';
    case 'succeeded':
      return '成功';
    case 'failed':
      return '失败';
    case 'cancelled':
      return '已取消';
    default:
      return status;
  }
}

export const PoolDetailDrawer: React.FC<PoolDetailDrawerProps> = ({
  open,
  pool,
  libraryDisplayName,
  logicalLibraryLabel,
  capacityStats,
  unit,
  loading,
  error,
  tapes,
  tapesLoading,
  tapesError,
  relatedTasks,
  onClose,
}) => {
  const tapeColumns: ColumnsType<PoolTapeSummaryItem> = [
    {
      title: '条码',
      dataIndex: 'barcode',
      key: 'barcode',
      render: (barcode: string) => <MonoText>{barcode}</MonoText>,
    },
    {
      title: '在线状态',
      key: 'online',
      render: (_, record) => {
        if (record.blacklisted) {
          return <StatusPill tone="error">已拉黑</StatusPill>;
        }
        if (record.offline === true || record.online === false) {
          return <StatusPill tone="warning">离线</StatusPill>;
        }
        if (record.online === true) {
          return <StatusPill tone="ok">在线</StatusPill>;
        }
        return <StatusPill tone="neutral">未知</StatusPill>;
      },
    },
    {
      title: '已用 / 总容量',
      key: 'capacity',
      render: (_, record) => (
        <MonoText>
          {formatCapacityDisplay(record.used, unit)} / {formatCapacityDisplay(record.usable, unit)}
        </MonoText>
      ),
    },
    {
      title: '剩余空间',
      key: 'available',
      render: (_, record) => <MonoText>{formatCapacityDisplay(record.available, unit)}</MonoText>,
    },
  ];

  const taskColumns: ColumnsType<ManagementTask> = [
    {
      title: '任务编号',
      dataIndex: 'operation',
      key: 'operation',
      render: (op: string) => <MonoText copyable>{op}</MonoText>,
    },
    {
      title: '状态',
      dataIndex: 'status',
      key: 'status',
      render: (status: string) => (
        <StatusPill tone={getTaskTone(status)}>{getTaskStatusLabel(status)}</StatusPill>
      ),
    },
  ];

  return (
    <Drawer
      open={open}
      onClose={onClose}
      width={680}
      destroyOnHidden
      title={
        <Space>
          <span>磁带池详情</span>
          {pool && <Tag color="blue">{pool.name}</Tag>}
        </Space>
      }
    >
      {!pool ? null : (
        <Spin spinning={loading}>
          <Space direction="vertical" size={16} style={{ width: '100%' }}>
            {error && (
              <Alert
                type="warning"
                showIcon
                message="刷新最新磁带池详情失败，当前显示上次采集的数据"
                description={error}
              />
            )}

            <Descriptions title="基础信息" bordered size="small" column={2}>
              <Descriptions.Item label="名称">{pool.name}</Descriptions.Item>
              <Descriptions.Item label="磁带池 UUID">
                <MonoText copyable>{pool.id}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="所属物理带库">
                {libraryDisplayName || pool.library_serial}
              </Descriptions.Item>
              <Descriptions.Item label="逻辑库">{logicalLibraryLabel}</Descriptions.Item>
              <Descriptions.Item label="成员盘数">
                {capacityStats ? `${capacityStats.memberCount} 盘` : `${tapes.length} 盘`}
              </Descriptions.Item>
              <Descriptions.Item label="有效容量覆盖率">
                {capacityStats ? capacityStats.coverageLabel : '—'}
              </Descriptions.Item>
              <Descriptions.Item label="已用空间">
                <MonoText>
                  {capacityStats ? formatCapacityDisplay(capacityStats.totalUsed, unit) : '—'}
                </MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="剩余空间">
                <MonoText>
                  {capacityStats ? formatCapacityDisplay(capacityStats.totalAvailable, unit) : '—'}
                </MonoText>
              </Descriptions.Item>
            </Descriptions>

            <Descriptions title="容量与访问策略" bordered size="small" column={2}>
              <Descriptions.Item label="介质限制">
                <MonoText>{pool.policy?.media_restriction ?? 'none'}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="文件上限">
                <MonoText>{String(pool.file_limit)}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="挂载限制">
                <MonoText>{String(pool.policy?.mount_limit ?? 0)}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="低空间提醒">
                {pool.policy?.low_space_warning_enabled
                  ? `开启（阈值 ${pool.policy.low_space_warning_threshold} GiB）`
                  : '关闭'}
              </Descriptions.Item>
              <Descriptions.Item label="无空间提醒" span={2}>
                {pool.policy?.no_space_warning_enabled ? '开启' : '关闭'}
              </Descriptions.Item>
            </Descriptions>

            <Divider style={{ margin: '4px 0' }} />

            <div>
              <Typography.Title level={5} style={{ marginTop: 0, marginBottom: 8 }}>
                成员磁带列表（{tapes.length} 盘）
              </Typography.Title>
              <Typography.Text
                type="secondary"
                style={{ display: 'block', marginBottom: 8, fontSize: 12 }}
              >
                已有池成员的格式化、导入、取消分配、上下线与空间回收请前往「磁带」页面执行。
              </Typography.Text>
              {tapesError && (
                <Alert
                  type="warning"
                  showIcon
                  message="加载成员磁带失败"
                  description={tapesError}
                  style={{ marginBottom: 8 }}
                />
              )}
              <Table<PoolTapeSummaryItem>
                rowKey="barcode"
                size="small"
                loading={tapesLoading}
                columns={tapeColumns}
                dataSource={tapes}
                pagination={false}
                locale={{ emptyText: '当前磁带池暂无成员磁带' }}
              />
            </div>

            <Divider style={{ margin: '4px 0' }} />

            <div>
              <Typography.Title level={5} style={{ marginTop: 0, marginBottom: 8 }}>
                相关任务
              </Typography.Title>
              <Table<ManagementTask>
                rowKey="operation"
                size="small"
                columns={taskColumns}
                dataSource={relatedTasks}
                pagination={false}
                locale={{ emptyText: '暂无本会话关联任务记录' }}
              />
            </div>
          </Space>
        </Spin>
      )}
    </Drawer>
  );
};
