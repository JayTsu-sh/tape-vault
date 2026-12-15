import React, { useEffect, useState } from 'react';
import { Alert, Button, Descriptions, Divider, Drawer, Space, Spin, Tag, Typography } from 'antd';
import { MonoText } from '@/components/MonoText';
import { StatusPill } from '@/components/StatusPill';
import type { StatusPillTone } from '@/components/StatusPill';
import { formatApiError } from '@/services/http';
import {
  formatCapacityBytes,
  getLibraryTape,
  getPoolTape,
  getTapePolicy,
  resolveTapePoolId,
  resolveTapePoolName,
  resolveTapeRevision,
  resolveTapeVolumeUuid,
} from '@/services/tapesApi';
import type { CapacityUnit, EnrichedTape, TapePolicyResponse } from '@/services/tapesApi';

export type TapeActionType =
  | 'move'
  | 'assign'
  | 'unassign'
  | 'import'
  | 'online'
  | 'offline'
  | 'set'
  | 'validate'
  | 'reclaim';

export interface TapeDetailDrawerProps {
  open: boolean;
  tape: EnrichedTape | null;
  librarySerial: string | null;
  namespace: string | null;
  logicalLibrary?: string;
  unit: CapacityUnit;
  isReadOnly?: boolean;
  onClose: () => void;
  onTriggerAction: (action: TapeActionType, tape: EnrichedTape) => void;
}

export function getTapeStatusMeta(tape: EnrichedTape): { tone: StatusPillTone; label: string } {
  if (tape.blacklisted || tape.assignment?.blacklisted) {
    return { tone: 'error', label: '已拉黑' };
  }
  const isOffline =
    tape.offline === true || tape.online === false || tape.assignment?.online === false;
  if (isOffline) {
    return { tone: 'warning', label: '已下线' };
  }
  const status = (tape.status ?? '').toLowerCase();
  const state = (tape.state ?? '').toLowerCase();
  if (status === 'error' || state === 'missing' || state === 'require_replace') {
    return { tone: 'error', label: tape.state || '异常' };
  }
  if (status === 'warning' || status === 'degraded' || state === 'require_validate') {
    return { tone: 'warning', label: tape.state || '告警' };
  }
  if (status === 'ok') {
    return { tone: 'ok', label: tape.state || '正常' };
  }
  return { tone: 'neutral', label: tape.state || tape.status || '未知' };
}

export function formatTapeLocation(tape: EnrichedTape): string {
  const kind = tape.location_kind;
  const addr = tape.address;
  const kindMap: Record<string, string> = {
    homeslot: '存储槽',
    ieslot: 'I/E 槽',
    drive: '驱动器',
    robot: '机械手',
  };
  if (!kind && addr === null) {
    return '-';
  }
  if (!kind && addr === undefined) {
    return '-';
  }
  const label = kind ? (kindMap[kind] ?? kind) : '位置';
  return addr !== null && addr !== undefined ? `${label} #${addr}` : label;
}

export const TapeDetailDrawer: React.FC<TapeDetailDrawerProps> = ({
  open,
  tape,
  librarySerial,
  namespace,
  logicalLibrary,
  unit,
  isReadOnly = false,
  onClose,
  onTriggerAction,
}) => {
  const [detailTape, setDetailTape] = useState<EnrichedTape | null>(tape);
  const [policyResp, setPolicyResp] = useState<TapePolicyResponse | null>(null);
  const [loading, setLoading] = useState(false);
  const [detailError, setDetailError] = useState<string | null>(null);
  const [policyError, setPolicyError] = useState<string | null>(null);

  useEffect(() => {
    setDetailTape(tape);
    setPolicyResp(null);
    setDetailError(null);
    setPolicyError(null);

    if (!open || !tape || !librarySerial || !namespace) {
      return undefined;
    }

    const controller = new AbortController();
    setLoading(true);
    const poolId = resolveTapePoolId(tape);

    const detailPromise = poolId
      ? getPoolTape(librarySerial, namespace, poolId, tape.barcode, logicalLibrary, controller.signal)
      : getLibraryTape(librarySerial, namespace, tape.barcode, logicalLibrary, controller.signal);

    const policyPromise = getTapePolicy(librarySerial, tape.barcode, controller.signal);

    void Promise.allSettled([detailPromise, policyPromise]).then(([detailRes, policyRes]) => {
      if (controller.signal.aborted) {
        return;
      }
      if (detailRes.status === 'fulfilled') {
        setDetailTape(detailRes.value.tape);
      } else {
        setDetailError(formatApiError(detailRes.reason));
      }

      if (policyRes.status === 'fulfilled') {
        setPolicyResp(policyRes.value);
      } else {
        setPolicyError(formatApiError(policyRes.reason));
      }
      setLoading(false);
    });

    return () => {
      controller.abort();
    };
  }, [open, tape, librarySerial, namespace, logicalLibrary]);

  const active = detailTape ?? tape;
  const poolId = active ? resolveTapePoolId(active) : null;
  const poolName = active ? resolveTapePoolName(active) : null;
  const volumeUuid = active ? resolveTapeVolumeUuid(active) : null;
  const revision = active ? resolveTapeRevision(active) : null;
  const isPooled = Boolean(poolId);
  const statusMeta = active ? getTapeStatusMeta(active) : { tone: 'neutral' as const, label: '-' };

  return (
    <Drawer
      open={open}
      onClose={onClose}
      width={620}
      destroyOnHidden
      title={
        <Space>
          <span>磁带详情</span>
          {active && <MonoText copyable>{active.barcode}</MonoText>}
        </Space>
      }
      extra={
        active ? (
          <Space size={8}>
            <Button size="small" disabled={isReadOnly} onClick={() => onTriggerAction('move', active)}>
              移动
            </Button>
            {isPooled ? (
              <Button
                size="small"
                danger
                disabled={isReadOnly}
                onClick={() => onTriggerAction('reclaim', active)}
              >
                回收
              </Button>
            ) : (
              <Button
                size="small"
                type="primary"
                disabled={isReadOnly}
                onClick={() => onTriggerAction('assign', active)}
              >
                入池
              </Button>
            )}
          </Space>
        ) : null
      }
    >
      {!active ? null : (
        <Spin spinning={loading}>
          <Space direction="vertical" size={16} style={{ width: '100%' }}>
            {detailError && (
              <Alert
                type="warning"
                showIcon
                message="刷新最新磁带详情失败，当前显示列表快照"
                description={detailError}
              />
            )}

            <Descriptions title="基础属性与归属" bordered size="small" column={2}>
              <Descriptions.Item label="条码">
                <MonoText copyable>{active.barcode}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="状态">
                <StatusPill tone={statusMeta.tone}>{statusMeta.label}</StatusPill>
              </Descriptions.Item>
              <Descriptions.Item label="物理带库">
                <MonoText>{active.library_serial ?? librarySerial ?? '-'}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="物理位置">{formatTapeLocation(active)}</Descriptions.Item>
              <Descriptions.Item label="所属存储池">
                {isPooled ? (
                  <Space direction="vertical" size={0}>
                    <span>{poolName ?? '-'}</span>
                    <MonoText copyable>{poolId}</MonoText>
                  </Space>
                ) : (
                  <Tag>未分池</Tag>
                )}
              </Descriptions.Item>
              <Descriptions.Item label="卷 UUID">
                <MonoText copyable>{volumeUuid}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="Revision">
                <MonoText>{revision !== null ? String(revision) : '-'}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="存在状态">
                <MonoText>{active.presence ?? '-'}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="上下线状态">
                {active.online === false || active.offline === true
                  ? '离线'
                  : active.online === true
                    ? '在线'
                    : '-'}
              </Descriptions.Item>
              <Descriptions.Item label="黑名单">
                {active.blacklisted || active.assignment?.blacklisted ? (
                  <Tag color="red">已拉黑</Tag>
                ) : (
                  <Tag color="default">正常</Tag>
                )}
              </Descriptions.Item>
              <Descriptions.Item label="离线备注" span={2}>
                {active.offline_message ?? active.assignment?.offline_message ?? '-'}
              </Descriptions.Item>
              <Descriptions.Item label="清洁带" span={2}>
                {active.cleaning ? `是 (${active.cleaning_source ?? 'unknown'})` : '否'}
              </Descriptions.Item>
            </Descriptions>

            <Descriptions
              title={`容量明细（${unit === 'binary' ? '二进制 TiB/GiB' : '十进制 TB/GB'}）`}
              bordered
              size="small"
              column={2}
            >
              <Descriptions.Item label="总可用容量">
                <MonoText>{formatCapacityBytes(active.usable, unit)}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="已用容量">
                <MonoText>{formatCapacityBytes(active.used, unit)}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="剩余容量">
                <MonoText>{formatCapacityBytes(active.available, unit)}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="容量来源">
                <MonoText>{active.capacity_source ?? '-'}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="有效数据量">
                <MonoText>{formatCapacityBytes(active.live_bytes, unit)}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="有效对象数">
                <MonoText>
                  {active.live_data_objects !== null && active.live_data_objects !== undefined
                    ? String(active.live_data_objects)
                    : '-'}
                </MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="可回收空间" span={2}>
                <Space>
                  <MonoText>{formatCapacityBytes(active.reclaimable_bytes, unit)}</MonoText>
                  {typeof active.reclaimable === 'number' && (
                    <Typography.Text type="secondary">
                      （占比 {active.reclaimable}%）
                    </Typography.Text>
                  )}
                </Space>
              </Descriptions.Item>
            </Descriptions>

            <Divider style={{ margin: '4px 0' }} />

            <div>
              <Typography.Title level={5} style={{ marginTop: 0, marginBottom: 8 }}>
                磁带策略（/admin/policy）
              </Typography.Title>
              {policyError ? (
                <Alert
                  type="info"
                  showIcon
                  message="未获取到磁带策略"
                  description={policyError}
                />
              ) : policyResp ? (
                <Descriptions bordered size="small" column={2}>
                  {Object.entries(policyResp.policy ?? {}).map(([k, v]) => (
                    <Descriptions.Item key={k} label={k}>
                      <MonoText>{typeof v === 'object' ? JSON.stringify(v) : String(v)}</MonoText>
                    </Descriptions.Item>
                  ))}
                </Descriptions>
              ) : (
                <Typography.Text type="secondary">暂无策略信息</Typography.Text>
              )}
            </div>
          </Space>
        </Spin>
      )}
    </Drawer>
  );
};
