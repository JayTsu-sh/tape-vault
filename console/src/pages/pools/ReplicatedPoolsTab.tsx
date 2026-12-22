import React, { useMemo, useState } from 'react';
import { Alert, Button, Card, Input, Space, Table, Tag, Typography } from 'antd';
import type { ColumnsType } from 'antd/es/table';
import { SearchOutlined } from '@ant-design/icons';
import { MonoText } from '@/components/MonoText';
import { StatusPill } from '@/components/StatusPill';
import type { StatusPillTone } from '@/components/StatusPill';
import { formatUserFacingError } from '@/services/http';
import {
  getReplicatedPool,
  loadReplicatedPoolReceipts,
  saveReplicatedPoolReceipt,
} from '@/services/poolsApi';
import type { ReplicatedPoolRecord } from '@/services/poolsApi';
import type { LibrarySummary } from '@/services/types';

export interface ReplicatedPoolsTabProps {
  libraries: LibrarySummary[];
  selectedLibrarySerial: string | null;
}

interface ReplicatedTreeRow {
  key: string;
  isParent: boolean;
  name: string;
  id: string;
  librarySerial?: string;
  memberCount?: number;
  status: string;
  conflictSummary?: string | null;
  crossLibraryNote?: string | null;
  children?: ReplicatedTreeRow[];
}

function getReplicatedStatusTone(status: string): StatusPillTone {
  const s = status.toLowerCase();
  if (s === 'succeeded' || s === 'ready' || s === 'active' || s === 'ok') {
    return 'ok';
  }
  if (s === 'running' || s === 'creating' || s === 'queued' || s === 'pending') {
    return 'warning';
  }
  if (s === 'failed' || s === 'blocked' || s === 'conflict' || s === 'error') {
    return 'error';
  }
  return 'neutral';
}

function getReplicatedStatusLabel(status: string): string {
  const s = status.toLowerCase();
  if (s === 'succeeded' || s === 'ready' || s === 'active' || s === 'ok') {
    return '可用';
  }
  if (s === 'queued') {
    return '排队中';
  }
  if (s === 'running' || s === 'creating') {
    return '创建中';
  }
  if (s === 'failed') {
    return '失败';
  }
  if (s === 'blocked' || s === 'conflict') {
    return '存在冲突';
  }
  return status || '未知';
}

export const ReplicatedPoolsTab: React.FC<ReplicatedPoolsTabProps> = ({
  libraries,
  selectedLibrarySerial,
}) => {
  const [lookupId, setLookupId] = useState<string>('');
  const [loading, setLoading] = useState<boolean>(false);
  const [error, setError] = useState<string | null>(null);
  const [records, setRecords] = useState<ReplicatedPoolRecord[]>(() =>
    loadReplicatedPoolReceipts(),
  );
  const [expandedKeys, setExpandedKeys] = useState<React.Key[]>(() =>
    loadReplicatedPoolReceipts().map((r) => `parent:${r.id}`),
  );

  const libraryNameMap = useMemo(() => {
    const map = new Map<string, string>();
    libraries.forEach((lib) => {
      map.set(
        lib.library_serial,
        lib.name && lib.name !== lib.library_serial
          ? `${lib.name} (${lib.library_serial})`
          : lib.library_serial,
      );
    });
    return map;
  }, [libraries]);

  const getLibDisplay = (serial: string): string => libraryNameMap.get(serial) ?? serial;

  const handleLookup = async () => {
    const trimmed = lookupId.trim();
    if (!trimmed) {
      setError('请输入多副本父池 UUID');
      return;
    }
    setLoading(true);
    setError(null);
    try {
      const record = await getReplicatedPool(trimmed);
      const updated = saveReplicatedPoolReceipt(record);
      setRecords(updated);
      setExpandedKeys((prev) => {
        const key = `parent:${record.id}`;
        return prev.includes(key) ? prev : [...prev, key];
      });
      setLookupId('');
    } catch (err) {
      setError(formatUserFacingError(err));
    } finally {
      setLoading(false);
    }
  };

  const treeData: ReplicatedTreeRow[] = useMemo(() => {
    const visible = selectedLibrarySerial
      ? records.filter((rec) =>
          rec.members.some((m) => m.library_serial === selectedLibrarySerial),
        )
      : records;

    return visible.map((rec) => {
      const otherLibraries = selectedLibrarySerial
        ? Array.from(
            new Set(
              rec.members
                .map((m) => m.library_serial)
                .filter((s) => s !== selectedLibrarySerial),
            ),
          )
        : [];

      return {
        key: `parent:${rec.id}`,
        isParent: true,
        name: rec.name,
        id: rec.id,
        memberCount: rec.members.length,
        status: rec.status,
        conflictSummary: rec.conflict_summary,
        crossLibraryNote:
          otherLibraries.length > 0
            ? `含跨库成员：${otherLibraries.map((s) => getLibDisplay(s)).join('、')}`
            : null,
        children: rec.members.map((member) => {
          const isOtherLib =
            Boolean(selectedLibrarySerial) && member.library_serial !== selectedLibrarySerial;
          return {
            key: `member:${rec.id}:${member.pool_id}`,
            isParent: false,
            name: member.pool_name || member.pool_id,
            id: member.pool_id,
            librarySerial: member.library_serial,
            status: member.status || 'ok',
            conflictSummary: member.detail || null,
            crossLibraryNote: isOtherLib
              ? `跨库成员 · 位于 ${getLibDisplay(member.library_serial)}`
              : null,
          };
        }),
      };
    });
  }, [records, selectedLibrarySerial, libraryNameMap]);

  const columns: ColumnsType<ReplicatedTreeRow> = [
    {
      title: '父池 / 成员池名称',
      key: 'name',
      width: 280,
      render: (_, row) => (
        <Space direction="vertical" size={0}>
          <Space size={6} wrap>
            <Typography.Text strong={row.isParent}>{row.name}</Typography.Text>
            {row.isParent ? <Tag color="geekblue">多副本父池</Tag> : <Tag>成员池</Tag>}
            {row.crossLibraryNote && <Tag color="orange">{row.crossLibraryNote}</Tag>}
          </Space>
          <Typography.Text type="secondary" style={{ fontSize: 11 }}>
            <MonoText copyable>{row.id}</MonoText>
          </Typography.Text>
        </Space>
      ),
    },
    {
      title: '成员数 / 所属物理库',
      key: 'scope',
      width: 200,
      render: (_, row) =>
        row.isParent ? (
          <span>{row.memberCount ?? 0} 个底层池</span>
        ) : (
          <span>{row.librarySerial ? getLibDisplay(row.librarySerial) : '—'}</span>
        ),
    },
    {
      title: '创建状态',
      key: 'status',
      width: 120,
      render: (_, row) => (
        <StatusPill tone={getReplicatedStatusTone(row.status)}>
          {getReplicatedStatusLabel(row.status)}
        </StatusPill>
      ),
    },
    {
      title: '冲突摘要',
      key: 'conflict',
      render: (_, row) =>
        row.conflictSummary ? (
          <Typography.Text type="danger">{row.conflictSummary}</Typography.Text>
        ) : (
          <Typography.Text type="secondary">{row.isParent ? '无冲突' : '—'}</Typography.Text>
        ),
    },
  ];

  return (
    <Space direction="vertical" size={16} style={{ width: '100%' }}>
      <Alert
        type="info"
        showIcon
        message="多副本池（按 ID 查询）"
        description="此处仅展示本次按父池 UUID 查询的记录或本会话创建回执，不代表系统中的全部多副本池。多副本父池仅表达底层普通磁带池的副本关系，不重复计算物理容量。"
      />

      <Card size="small" style={{ borderColor: '#e0e7ef', borderRadius: 6 }}>
        <Space wrap size={10} style={{ width: '100%' }}>
          <Input
            aria-label="按 ID 查询多副本池"
            style={{ width: 380 }}
            value={lookupId}
            onChange={(e) => setLookupId(e.target.value)}
            onPressEnter={() => void handleLookup()}
            placeholder="输入多副本父池 UUID（按 ID 查询）"
          />
          <Button
            type="primary"
            icon={<SearchOutlined />}
            loading={loading}
            onClick={() => void handleLookup()}
          >
            按 ID 查询
          </Button>
        </Space>

        {error && (
          <Alert
            type="error"
            showIcon
            message="查询多副本池失败"
            description={error}
            style={{ marginTop: 12 }}
            closable
            onClose={() => setError(null)}
          />
        )}
      </Card>

      <Table<ReplicatedTreeRow>
        rowKey="key"
        columns={columns}
        dataSource={treeData}
        pagination={false}
        size="middle"
        expandable={{
          expandedRowKeys: expandedKeys,
          onExpandedRowsChange: (keys) => setExpandedKeys([...keys]),
        }}
        locale={{
          emptyText: '暂无已查询的多副本池记录，请在上方输入父池 UUID 进行按 ID 查询',
        }}
      />
    </Space>
  );
};
