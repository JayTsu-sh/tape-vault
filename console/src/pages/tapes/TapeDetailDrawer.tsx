import React, { useEffect, useState } from 'react';
import { Alert, Button, Descriptions, Divider, Drawer, Space, Spin, Tag, Typography } from 'antd';
import { MonoText } from '@/components/MonoText';
import { formatDisplayTime } from '@/components/PageHeaderBar';
import { StatusPill } from '@/components/StatusPill';
import type { StatusPillTone } from '@/components/StatusPill';
import { formatUserFacingError } from '@/services/http';
import {
  formatCapacityDisplay,
  getLibraryTape,
  getPoolTape,
  getTapeLibrarySerial,
  getTapePolicy,
  isTapeInSharedIe,
  resolveTapeLocationAddress,
  resolveTapeLocationKind,
  resolveTapeLogicalLibraryId,
  resolveTapeLogicalLibraryName,
  resolveTapePoolId,
  resolveTapePoolName,
  resolveTapePresence,
  resolveTapePurpose,
  resolveTapeVolumeUuid,
} from '@/services/tapesApi';
import type { CapacityUnit, EnrichedTape, TapePolicyResponse } from '@/services/tapesApi';

export type TapeActionType =
  | 'move_ie'
  | 'move_home'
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
  libraryDisplayName?: string | null;
  namespace: string | null;
  logicalLibrary?: string;
  ownedByOtherLogicalLibrary?: boolean;
  unit: CapacityUnit;
  isReadOnly?: boolean;
  onClose: () => void;
  onTriggerAction: (action: TapeActionType, tape: EnrichedTape) => void;
  onOpenSharedIe?: (librarySerial: string) => void;
}

export function getTapePresenceMeta(tape: EnrichedTape): { tone: StatusPillTone; label: string } {
  const presence = resolveTapePresence(tape);
  if (presence === 'observed') {
    return { tone: 'ok', label: '已发现' };
  }
  if (presence === 'not_observed') {
    return { tone: 'warning', label: '本次未发现' };
  }
  return { tone: 'neutral', label: '库存未知' };
}

export function getTapeOnlineMeta(tape: EnrichedTape): { tone: StatusPillTone; label: string } {
  if (tape.blacklisted || tape.assignment?.blacklisted) {
    return { tone: 'error', label: '已拉黑' };
  }
  const isOffline =
    tape.offline === true || tape.online === false || tape.assignment?.online === false;
  if (isOffline) {
    return { tone: 'warning', label: '离线' };
  }
  if (tape.online === true || tape.assignment?.online === true) {
    return { tone: 'ok', label: '在线' };
  }
  return { tone: 'neutral', label: '未知' };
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
    return { tone: 'ok', label: '正常' };
  }
  return { tone: 'neutral', label: tape.state || tape.status || '未知' };
}

export function formatSlotNumber(addr: number): string {
  return String(addr).padStart(2, '0');
}

export function formatTapeLocation(tape: EnrichedTape): string {
  const kind = resolveTapeLocationKind(tape);
  const addr = resolveTapeLocationAddress(tape);
  const driveSerial =
    tape.location && typeof tape.location.drive_serial === 'string'
      ? tape.location.drive_serial
      : null;

  if (kind === 'ieslot') {
    return addr !== null ? `共享 I/E · ${formatSlotNumber(addr)}` : '共享 I/E';
  }
  if (kind === 'homeslot') {
    return addr !== null ? `存储槽 ${formatSlotNumber(addr)}` : '存储槽';
  }
  if (kind === 'drive') {
    if (driveSerial) {
      return `驱动器 ${driveSerial}`;
    }
    return addr !== null ? `驱动器 ${formatSlotNumber(addr)}` : '驱动器';
  }
  if (kind === 'robot') {
    return '机械手';
  }
  if (tape.location && typeof tape.location.label === 'string' && tape.location.label.trim()) {
    return tape.location.label.trim();
  }
  return '位置未知';
}

export function formatTapeLocationWithLibrary(
  tape: EnrichedTape,
  libraryDisplayName?: string | null,
): string {
  const kind = resolveTapeLocationKind(tape);
  const addr = resolveTapeLocationAddress(tape);
  const libLabel = libraryDisplayName || getTapeLibrarySerial(tape);
  if (kind === 'ieslot' && libLabel) {
    return addr !== null
      ? `${libLabel} · 共享 I/E ${formatSlotNumber(addr)}`
      : `${libLabel} · 共享 I/E`;
  }
  return formatTapeLocation(tape);
}

function extractObservedAt(tape: EnrichedTape): string | null {
  const obs = tape.observation ?? tape.inventory_observation;
  if (obs && typeof obs.observed_at === 'string' && obs.observed_at.trim()) {
    return obs.observed_at;
  }
  return null;
}

export const TapeDetailDrawer: React.FC<TapeDetailDrawerProps> = ({
  open,
  tape,
  librarySerial,
  libraryDisplayName,
  namespace,
  logicalLibrary,
  ownedByOtherLogicalLibrary = false,
  unit,
  isReadOnly = false,
  onClose,
  onTriggerAction,
  onOpenSharedIe,
}) => {
  const [detailTape, setDetailTape] = useState<EnrichedTape | null>(tape);
  const [policyResp, setPolicyResp] = useState<TapePolicyResponse | null>(null);
  const [loading, setLoading] = useState(false);
  const [detailError, setDetailError] = useState<string | null>(null);
  const [policyError, setPolicyError] = useState<string | null>(null);

  const effectiveSerial = tape ? getTapeLibrarySerial(tape, librarySerial) : librarySerial;

  useEffect(() => {
    setDetailTape(tape);
    setPolicyResp(null);
    setDetailError(null);
    setPolicyError(null);

    if (!open || !tape || !effectiveSerial || !namespace) {
      return undefined;
    }

    const controller = new AbortController();
    setLoading(true);
    const poolId = resolveTapePoolId(tape);

    const detailPromise = poolId
      ? getPoolTape(
          effectiveSerial,
          namespace,
          poolId,
          tape.barcode,
          ownedByOtherLogicalLibrary ? undefined : logicalLibrary,
          controller.signal,
        )
      : getLibraryTape(
          effectiveSerial,
          namespace,
          tape.barcode,
          ownedByOtherLogicalLibrary ? undefined : logicalLibrary,
          controller.signal,
        );

    const policyPromise = getTapePolicy(effectiveSerial, tape.barcode, controller.signal);

    void Promise.allSettled([detailPromise, policyPromise]).then(([detailRes, policyRes]) => {
      if (controller.signal.aborted) {
        return;
      }
      if (detailRes.status === 'fulfilled') {
        setDetailTape({
          ...tape,
          ...detailRes.value.tape,
          library_serial:
            detailRes.value.tape.library_serial ||
            detailRes.value.library_serial ||
            effectiveSerial,
        });
      } else {
        setDetailError(formatUserFacingError(detailRes.reason));
      }

      if (policyRes.status === 'fulfilled') {
        setPolicyResp(policyRes.value);
      } else {
        setPolicyError(formatUserFacingError(policyRes.reason));
      }
      setLoading(false);
    });

    return () => {
      controller.abort();
    };
  }, [open, tape, effectiveSerial, namespace, logicalLibrary, ownedByOtherLogicalLibrary]);

  const active = detailTape ?? tape;
  const purpose = active ? resolveTapePurpose(active) : 'data';
  const isCleaning = purpose === 'cleaning';
  const presence = active ? resolveTapePresence(active) : 'unknown';
  const presenceMeta = active
    ? getTapePresenceMeta(active)
    : { tone: 'neutral' as const, label: '库存未知' };
  const onlineMeta = active
    ? getTapeOnlineMeta(active)
    : { tone: 'neutral' as const, label: '未知' };
  const poolId = active ? resolveTapePoolId(active) : null;
  const poolName = active ? resolveTapePoolName(active) : null;
  const volumeUuid = active ? resolveTapeVolumeUuid(active) : null;
  const logicalLibName = active ? resolveTapeLogicalLibraryName(active) : null;
  const logicalLibId = active ? resolveTapeLogicalLibraryId(active) : null;
  const isPooled = Boolean(poolId);
  const inSharedIe = active ? isTapeInSharedIe(active) : false;
  const observedAt = active ? extractObservedAt(active) : null;
  const disabledReason =
    active?.disabled_reason ?? active?.offline_message ?? active?.assignment?.offline_message ?? null;
  const libLabel = libraryDisplayName || effectiveSerial || '—';

  const canMutateDataTape = !isCleaning && !isReadOnly && !ownedByOtherLogicalLibrary;

  return (
    <Drawer
      open={open}
      onClose={onClose}
      width={660}
      destroyOnHidden
      title={
        <Space>
          <span>磁带详情</span>
          {active && <MonoText copyable>{active.barcode}</MonoText>}
          {active && (
            <Tag color={isCleaning ? 'purple' : 'blue'}>{isCleaning ? '清洗带' : '数据带'}</Tag>
          )}
        </Space>
      }
      extra={
        active && !isCleaning && !ownedByOtherLogicalLibrary ? (
          <Space size={8} wrap>
            <Button
              size="small"
              disabled={!canMutateDataTape}
              onClick={() => onTriggerAction(inSharedIe ? 'move_home' : 'move_ie', active)}
            >
              {inSharedIe ? '移回归位槽' : '移至进出口'}
            </Button>
            {isPooled ? (
              <Button
                size="small"
                danger
                disabled={!canMutateDataTape}
                onClick={() => onTriggerAction('reclaim', active)}
              >
                空间回收
              </Button>
            ) : (
              <>
                <Button
                  size="small"
                  type="primary"
                  disabled={!canMutateDataTape}
                  onClick={() => onTriggerAction('assign', active)}
                >
                  初始化并分配
                </Button>
                <Button
                  size="small"
                  disabled={!canMutateDataTape}
                  onClick={() => onTriggerAction('import', active)}
                >
                  导入已有数据
                </Button>
              </>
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
                message="刷新最新磁带详情失败，当前显示上次采集的数据"
                description={detailError}
              />
            )}

            {isCleaning && (
              <Alert
                type="info"
                showIcon
                message="清洗带仅用于驱动器清洁"
                description="该磁带为清洗带，保留在物理带库库存中，不支持初始化并分配、导入已有数据、取消分配、上线/下线、校验或空间回收等数据带操作。"
              />
            )}

            {isPooled && presence === 'not_observed' && (
              <Alert
                type="warning"
                showIcon
                message="已分池磁带本次未发现"
                description="本次库存观测未发现该磁带，仍保留其原磁带池与逻辑归属记录；未发现不能推断为已由人员取出、已导出或丢失，请结合物理带库盘点核实。"
              />
            )}

            {ownedByOtherLogicalLibrary && (
              <Alert
                type="info"
                showIcon
                message="当前磁带归属其他逻辑带库"
                description={`该磁带位于共享进出口或物理库存中，仍归属${logicalLibName ? `逻辑带库「${logicalLibName}」` : '原逻辑带库'}${poolName ? `及磁带池「${poolName}」` : ''}。当前逻辑带库视图不可将其移动或纳管至本逻辑带库。`}
              />
            )}

            <Descriptions title="基础属性与归属" bordered size="small" column={2}>
              <Descriptions.Item label="条码">
                <MonoText copyable>{active.barcode}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="用途">
                <Tag color={isCleaning ? 'purple' : 'blue'}>{isCleaning ? '清洗带' : '数据带'}</Tag>
              </Descriptions.Item>
              <Descriptions.Item label="物理带库">
                <span>{libLabel}</span>
              </Descriptions.Item>
              <Descriptions.Item label="逻辑归属">
                {logicalLibName ? (
                  <span>{logicalLibName}</span>
                ) : logicalLibId ? (
                  <MonoText>{logicalLibId}</MonoText>
                ) : isPooled ? (
                  <Typography.Text type="secondary">未指定逻辑库 / 物理库直管</Typography.Text>
                ) : (
                  <Typography.Text type="secondary">未分池</Typography.Text>
                )}
              </Descriptions.Item>
              <Descriptions.Item label="磁带池">
                {isPooled ? (
                  <Space direction="vertical" size={0}>
                    <span>{poolName ?? '—'}</span>
                    <MonoText copyable>{poolId}</MonoText>
                  </Space>
                ) : (
                  <Tag>未分池</Tag>
                )}
              </Descriptions.Item>
              <Descriptions.Item label="卷 UUID">
                {volumeUuid ? <MonoText copyable>{volumeUuid}</MonoText> : '—'}
              </Descriptions.Item>
              <Descriptions.Item label="库存状态">
                <StatusPill tone={presenceMeta.tone}>{presenceMeta.label}</StatusPill>
              </Descriptions.Item>
              <Descriptions.Item label="当前位置">
                <Space size={6} wrap>
                  <span>{formatTapeLocationWithLibrary(active, libLabel)}</span>
                  {inSharedIe && effectiveSerial && onOpenSharedIe && (
                    <Button
                      type="link"
                      size="small"
                      style={{ padding: 0, height: 'auto' }}
                      onClick={() => onOpenSharedIe(effectiveSerial)}
                    >
                      查看共享进出口
                    </Button>
                  )}
                </Space>
              </Descriptions.Item>
              <Descriptions.Item label="介质类型">{active.media_type ?? '—'}</Descriptions.Item>
              <Descriptions.Item label="在线状态">
                <StatusPill tone={onlineMeta.tone}>{onlineMeta.label}</StatusPill>
              </Descriptions.Item>
              <Descriptions.Item label="黑名单">
                {active.blacklisted || active.assignment?.blacklisted ? (
                  <Tag color="red">已拉黑</Tag>
                ) : (
                  <Tag color="default">正常</Tag>
                )}
              </Descriptions.Item>
              <Descriptions.Item label="禁用原因">{disabledReason ?? '—'}</Descriptions.Item>
              <Descriptions.Item label="最近观测">
                {observedAt ? formatDisplayTime(observedAt) : '—'}
              </Descriptions.Item>
              <Descriptions.Item label="关联任务">
                {active.task_id ? <MonoText copyable>{active.task_id}</MonoText> : '无'}
              </Descriptions.Item>
            </Descriptions>

            {!isCleaning && (
              <Descriptions
                title={`容量明细（${unit === 'binary' ? '二进制 GiB/TiB' : '十进制 GB/TB'}）`}
                bordered
                size="small"
                column={2}
              >
                <Descriptions.Item label="总可用容量">
                  <MonoText>{formatCapacityDisplay(active.usable, unit)}</MonoText>
                </Descriptions.Item>
                <Descriptions.Item label="已用容量">
                  <MonoText>{formatCapacityDisplay(active.used, unit)}</MonoText>
                </Descriptions.Item>
                <Descriptions.Item label="剩余容量">
                  <MonoText>{formatCapacityDisplay(active.available, unit)}</MonoText>
                </Descriptions.Item>
                <Descriptions.Item label="容量来源">{active.capacity_source ?? '—'}</Descriptions.Item>
                <Descriptions.Item label="可回收空间" span={2}>
                  <Space>
                    <MonoText>{formatCapacityDisplay(active.reclaimable_bytes, unit)}</MonoText>
                    {typeof active.reclaimable === 'number' && (
                      <Typography.Text type="secondary">（占比 {active.reclaimable}%）</Typography.Text>
                    )}
                  </Space>
                </Descriptions.Item>
              </Descriptions>
            )}

            <Divider style={{ margin: '4px 0' }} />

            <div>
              <Typography.Title level={5} style={{ marginTop: 0, marginBottom: 8 }}>
                磁带策略
              </Typography.Title>
              {policyError ? (
                <Alert
                  type="info"
                  showIcon
                  message="暂无磁带策略详情"
                  description={policyError}
                />
              ) : policyResp && Object.keys(policyResp.policy ?? {}).length > 0 ? (
                <Descriptions bordered size="small" column={2}>
                  {Object.entries(policyResp.policy).map(([k, v]) => (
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
