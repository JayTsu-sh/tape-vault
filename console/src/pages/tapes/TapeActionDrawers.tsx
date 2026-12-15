import React, { useEffect, useState } from 'react';
import {
  Alert,
  Button,
  Descriptions,
  Drawer,
  Input,
  Modal,
  Radio,
  Select,
  Space,
  Switch,
  Typography,
} from 'antd';
import { DestructiveConfirmModal } from '@/components/DestructiveConfirmModal';
import { MonoText } from '@/components/MonoText';
import type { SubmitStatefulActionParams } from '@/services/pendingIntents';
import {
  buildAssignTapeMutation,
  buildImportTapeMutation,
  buildMoveTapeMutation,
  buildOfflineTapeMutation,
  buildReclaimTapeMutation,
  buildSetTapeMutation,
  buildUnassignTapeMutation,
  resolveTapePoolId,
  resolveTapePoolName,
  resolveTapeRevision,
  resolveTapeVolumeUuid,
} from '@/services/tapesApi';
import type {
  EnrichedTape,
  TapeDestination,
  TapePoolSummary,
  TapeSetPatch,
} from '@/services/tapesApi';
import type { TapeActionType } from './TapeDetailDrawer';

export interface TapeActionDrawersProps {
  action: TapeActionType | null;
  tape: EnrichedTape | null;
  librarySerial: string | null;
  namespace: string | null;
  epoch: number | null;
  logicalLibrary?: string;
  pools: TapePoolSummary[];
  submitting: boolean;
  onClose: () => void;
  onSubmitMutation: (params: SubmitStatefulActionParams) => Promise<void>;
}

export const TapeActionDrawers: React.FC<TapeActionDrawersProps> = ({
  action,
  tape,
  librarySerial,
  namespace,
  epoch,
  logicalLibrary,
  pools,
  submitting,
  onClose,
  onSubmitMutation,
}) => {
  // Move state
  const [destination, setDestination] = useState<TapeDestination>('homeslot');

  // Assign state
  const [targetPool, setTargetPool] = useState<string>('');
  const [assignVolume, setAssignVolume] = useState<string>('');
  const [forceFormat, setForceFormat] = useState<boolean>(false);
  const [assignConfirmOpen, setAssignConfirmOpen] = useState<boolean>(false);

  // Import state
  const [importPath, setImportPath] = useState<string>('/');
  const [mergeTapes, setMergeTapes] = useState<boolean>(false);
  const [importVolume, setImportVolume] = useState<string>('');

  // Offline state
  const [offlineMessage, setOfflineMessage] = useState<string>('');

  // Set state
  const [patchBlacklisted, setPatchBlacklisted] = useState<boolean>(false);
  const [patchOffline, setPatchOffline] = useState<boolean>(false);
  const [patchOfflineMessage, setPatchOfflineMessage] = useState<string>('');

  // Reclaim state
  const [reclaimUnassign, setReclaimUnassign] = useState<boolean>(false);
  const [reclaimConfirmOpen, setReclaimConfirmOpen] = useState<boolean>(false);

  const [validationError, setValidationError] = useState<string | null>(null);

  useEffect(() => {
    setValidationError(null);
    setAssignConfirmOpen(false);
    setReclaimConfirmOpen(false);
    if (!tape || !action) {
      return;
    }
    const existingPoolId = resolveTapePoolId(tape);
    const existingVol = resolveTapeVolumeUuid(tape);

    if (action === 'move') {
      setDestination('homeslot');
    } else if (action === 'assign') {
      setTargetPool(existingPoolId ?? pools[0]?.id ?? '');
      setAssignVolume('');
      setForceFormat(false);
    } else if (action === 'import') {
      setImportPath('/');
      setMergeTapes(false);
      setImportVolume(existingVol ?? '');
    } else if (action === 'offline') {
      setOfflineMessage(tape.offline_message ?? tape.assignment?.offline_message ?? '');
    } else if (action === 'set') {
      setPatchBlacklisted(Boolean(tape.blacklisted ?? tape.assignment?.blacklisted));
      setPatchOffline(false);
      setPatchOfflineMessage('');
    } else if (action === 'reclaim') {
      setReclaimUnassign(false);
    }
  }, [action, tape, pools]);

  if (!tape || !action || !librarySerial || !namespace) {
    return null;
  }

  const poolId = resolveTapePoolId(tape);
  const poolName = resolveTapePoolName(tape);
  const volumeUuid = resolveTapeVolumeUuid(tape);
  const revision = resolveTapeRevision(tape);
  const isPooled = Boolean(poolId);

  const selectedPoolObj = pools.find((p) => p.id === targetPool);
  const selectedPoolDisplay = selectedPoolObj
    ? `${selectedPoolObj.name} (${selectedPoolObj.id})`
    : targetPool || '-';

  const requireEpoch = (): number | null => {
    if (epoch === null) {
      setValidationError('当前物理带库管理代次未就绪，请等待上下文加载完成后重试');
      return null;
    }
    return epoch;
  };

  const handleMoveSubmit = async () => {
    const activeEpoch = requireEpoch();
    if (activeEpoch === null) {
      return;
    }
    if (isPooled && revision === null) {
      setValidationError('当前已分池磁带缺少有效修订号（revision），无法提交移动');
      return;
    }
    setValidationError(null);
    const spec = buildMoveTapeMutation({
      serial: librarySerial,
      namespace,
      epoch: activeEpoch,
      barcode: tape.barcode,
      destination,
      pool: poolId,
      volume: isPooled ? volumeUuid : null,
      revision: isPooled ? revision : null,
      logicalLibrary,
    });
    await onSubmitMutation(spec);
    onClose();
  };

  const handleAssignNext = () => {
    if (requireEpoch() === null) {
      return;
    }
    if (!targetPool.trim()) {
      setValidationError('请选择或填写目标存储池 UUID');
      return;
    }
    if (isPooled && targetPool.trim() !== poolId) {
      setValidationError('已分池磁带重新分配仅支持保持原存储池；如需跨池迁移请先退池');
      return;
    }
    setValidationError(null);
    setAssignConfirmOpen(true);
  };

  const handleAssignConfirmed = async () => {
    const activeEpoch = requireEpoch();
    if (activeEpoch === null) {
      setAssignConfirmOpen(false);
      return;
    }
    const effectiveTargetPool = isPooled && poolId ? poolId : targetPool.trim();
    const spec = buildAssignTapeMutation({
      serial: librarySerial,
      namespace,
      epoch: activeEpoch,
      barcode: tape.barcode,
      targetPool: effectiveTargetPool,
      currentPool: poolId,
      volume: assignVolume.trim() || undefined,
      forceFormat,
      logicalLibrary,
    });
    try {
      await onSubmitMutation(spec);
      onClose();
    } finally {
      setAssignConfirmOpen(false);
    }
  };

  const handleUnassignConfirmed = async () => {
    const activeEpoch = requireEpoch();
    if (activeEpoch === null) {
      return;
    }
    if (!poolId || !volumeUuid) {
      setValidationError('当前磁带缺少所属存储池或卷 UUID，无法退池');
      return;
    }
    if (revision === null) {
      setValidationError('当前磁带缺少有效修订号（revision），无法退池');
      return;
    }
    const spec = buildUnassignTapeMutation({
      serial: librarySerial,
      namespace,
      epoch: activeEpoch,
      barcode: tape.barcode,
      pool: poolId,
      volume: volumeUuid,
      revision,
      logicalLibrary,
    });
    await onSubmitMutation(spec);
    onClose();
  };

  const handleImportSubmit = async () => {
    const activeEpoch = requireEpoch();
    if (activeEpoch === null) {
      return;
    }
    if (!poolId) {
      setValidationError('导入操作仅支持已分池磁带');
      return;
    }
    setValidationError(null);
    const spec = buildImportTapeMutation({
      serial: librarySerial,
      namespace,
      epoch: activeEpoch,
      barcode: tape.barcode,
      pool: poolId,
      volume: importVolume.trim() || null,
      path: importPath.trim() || '/',
      mergeTapes,
      logicalLibrary,
    });
    await onSubmitMutation(spec);
    onClose();
  };

  const handleOfflineSubmit = async () => {
    const activeEpoch = requireEpoch();
    if (activeEpoch === null) {
      return;
    }
    if (!poolId || !volumeUuid) {
      setValidationError('下线操作仅支持已分池且具备卷 UUID 的磁带');
      return;
    }
    if (revision === null) {
      setValidationError('当前磁带缺少有效修订号（revision），无法下线');
      return;
    }
    setValidationError(null);
    const spec = buildOfflineTapeMutation({
      serial: librarySerial,
      namespace,
      epoch: activeEpoch,
      barcode: tape.barcode,
      pool: poolId,
      volume: volumeUuid,
      revision,
      offlineMessage: offlineMessage.trim() || undefined,
      logicalLibrary,
    });
    await onSubmitMutation(spec);
    onClose();
  };

  const handleSetSubmit = async () => {
    const activeEpoch = requireEpoch();
    if (activeEpoch === null) {
      return;
    }
    if (!poolId || !volumeUuid) {
      setValidationError('属性设置仅支持已分池且具备卷 UUID 的磁带');
      return;
    }
    if (revision === null) {
      setValidationError('当前磁带缺少有效修订号（revision），无法更新属性');
      return;
    }
    const patch: TapeSetPatch = {
      blacklisted: patchBlacklisted,
    };
    if (patchOffline) {
      patch.online = false;
    }
    if (patchOfflineMessage.trim()) {
      patch.offline_message = patchOfflineMessage.trim();
    }
    setValidationError(null);
    const spec = buildSetTapeMutation({
      serial: librarySerial,
      namespace,
      epoch: activeEpoch,
      barcode: tape.barcode,
      pool: poolId,
      volume: volumeUuid,
      revision,
      patch,
      logicalLibrary,
    });
    await onSubmitMutation(spec);
    onClose();
  };

  const handleReclaimNext = () => {
    if (requireEpoch() === null) {
      return;
    }
    if (!poolId || !volumeUuid) {
      setValidationError('回收操作仅支持已分池且具备卷 UUID 的磁带');
      return;
    }
    if (revision === null) {
      setValidationError('当前磁带缺少有效修订号（revision），无法回收');
      return;
    }
    setValidationError(null);
    setReclaimConfirmOpen(true);
  };

  const handleReclaimConfirmed = async () => {
    const activeEpoch = requireEpoch();
    if (activeEpoch === null || !poolId || !volumeUuid || revision === null) {
      setReclaimConfirmOpen(false);
      return;
    }
    const spec = buildReclaimTapeMutation({
      serial: librarySerial,
      namespace,
      epoch: activeEpoch,
      barcode: tape.barcode,
      pool: poolId,
      volume: volumeUuid,
      revision,
      unassign: reclaimUnassign,
      logicalLibrary,
    });
    try {
      await onSubmitMutation(spec);
      onClose();
    } finally {
      setReclaimConfirmOpen(false);
    }
  };

  return (
    <>
      {/* Move Drawer */}
      <Drawer
        open={action === 'move'}
        onClose={onClose}
        width={480}
        destroyOnHidden
        title={
          <Space>
            <span>移动磁带（Move）</span>
            <MonoText>{tape.barcode}</MonoText>
          </Space>
        }
        footer={
          <Space style={{ float: 'right' }}>
            <Button onClick={onClose} disabled={submitting}>
              取消
            </Button>
            <Button type="primary" loading={submitting} onClick={() => void handleMoveSubmit()}>
              提交移动
            </Button>
          </Space>
        }
      >
        <Space direction="vertical" size={16} style={{ width: '100%' }}>
          {validationError && <Alert type="error" showIcon message={validationError} />}
          <Descriptions bordered size="small" column={1}>
            <Descriptions.Item label="目标条码">
              <MonoText>{tape.barcode}</MonoText>
            </Descriptions.Item>
            <Descriptions.Item label="接口层级">
              {isPooled ? (
                <span>
                  池级入口（存储池 <MonoText>{poolName ?? poolId}</MonoText>）
                </span>
              ) : (
                <span>未分池带库级入口（pool/volume/revision 显式为 null）</span>
              )}
            </Descriptions.Item>
          </Descriptions>

          <div>
            <Typography.Text strong style={{ display: 'block', marginBottom: 8 }}>
              目标槽位类型
            </Typography.Text>
            <Radio.Group
              value={destination}
              onChange={(e) => setDestination(e.target.value as TapeDestination)}
            >
              <Space direction="vertical">
                <Radio value="homeslot">存储槽 (homeslot)</Radio>
                <Radio value="ieslot">I/E 槽 (ieslot)</Radio>
              </Space>
            </Radio.Group>
          </div>
        </Space>
      </Drawer>

      {/* Assign Drawer */}
      <Drawer
        open={action === 'assign'}
        onClose={onClose}
        width={500}
        destroyOnHidden
        title={
          <Space>
            <span>分配磁带入池（Assign）</span>
            <MonoText>{tape.barcode}</MonoText>
          </Space>
        }
        footer={
          <Space style={{ float: 'right' }}>
            <Button onClick={onClose} disabled={submitting}>
              取消
            </Button>
            <Button type="primary" danger loading={submitting} onClick={handleAssignNext}>
              下一步：高危确认
            </Button>
          </Space>
        }
      >
        <Space direction="vertical" size={16} style={{ width: '100%' }}>
          {validationError && <Alert type="error" showIcon message={validationError} />}
          <Alert
            type="warning"
            showIcon
            message="入池操作包含格式化确认（confirm_format: true）"
            description="提交前须通过高危二次确认门禁。空白或可复用磁带将被格式化并写入 LTFS 卷标。"
          />
          <div>
            <Typography.Text strong style={{ display: 'block', marginBottom: 6 }}>
              目标存储池
            </Typography.Text>
            {pools.length > 0 ? (
              <Select
                style={{ width: '100%' }}
                value={targetPool || undefined}
                disabled={isPooled}
                onChange={(val) => setTargetPool(val)}
                placeholder="请选择目标存储池"
                options={pools.map((p) => ({
                  value: p.id,
                  label: `${p.name} (${p.id})`,
                }))}
              />
            ) : (
              <Input
                value={targetPool}
                disabled={isPooled}
                onChange={(e) => setTargetPool(e.target.value)}
                placeholder="请输入目标存储池 UUID"
              />
            )}
            {isPooled && (
              <Typography.Text
                type="secondary"
                style={{ display: 'block', marginTop: 4, fontSize: 12 }}
              >
                已分池磁带重新分配/格式化已锁定为当前所属存储池；如需跨池迁移，请先执行「退池 (Unassign)」。
              </Typography.Text>
            )}
          </div>

          <div>
            <Typography.Text strong style={{ display: 'block', marginBottom: 6 }}>
              卷 UUID（可选，留空自动生成）
            </Typography.Text>
            <Input
              value={assignVolume}
              onChange={(e) => setAssignVolume(e.target.value)}
              placeholder="留空由控制台自动生成标准 UUID"
            />
          </div>

          <Space align="center">
            <Switch checked={forceFormat} onChange={setForceFormat} />
            <Typography.Text>强制格式化（force_format）</Typography.Text>
          </Space>
        </Space>
      </Drawer>

      <DestructiveConfirmModal
        open={assignConfirmOpen}
        title="确认分配并格式化磁带"
        actionLabel="Assign（分配入池并确认格式化）"
        librarySerial={librarySerial}
        targetLabel={`${tape.barcode} -> 存储池 ${selectedPoolDisplay}`}
        impactSummary={`即将把磁带 ${tape.barcode} 分配至存储池 ${selectedPoolDisplay}，并提交 confirm_format=true${forceFormat ? ' 与 force_format=true（强制覆盖现有数据）' : ''}。格式化将不可逆地清空磁带原有内容。`}
        loading={submitting}
        onCancel={() => setAssignConfirmOpen(false)}
        onConfirm={handleAssignConfirmed}
      />

      {/* Unassign Confirmation Modal */}
      <Modal
        open={action === 'unassign'}
        title={`确认退池磁带 ${tape.barcode}`}
        okText="确认退池"
        cancelText="取消"
        confirmLoading={submitting}
        onOk={() => void handleUnassignConfirmed()}
        onCancel={onClose}
        destroyOnHidden
      >
        <Space direction="vertical" size={12} style={{ width: '100%' }}>
          {validationError && <Alert type="error" showIcon message={validationError} />}
          <Typography.Paragraph style={{ marginBottom: 0 }}>
            将磁带 <MonoText>{tape.barcode}</MonoText> 从存储池{' '}
            <MonoText>{poolName ?? poolId}</MonoText> 退回未分池状态（仅当零引用时服务端允许，不会擦除介质）。
          </Typography.Paragraph>
        </Space>
      </Modal>

      {/* Import Drawer */}
      <Drawer
        open={action === 'import'}
        onClose={onClose}
        width={480}
        destroyOnHidden
        title={
          <Space>
            <span>导入磁带索引（Import）</span>
            <MonoText>{tape.barcode}</MonoText>
          </Space>
        }
        footer={
          <Space style={{ float: 'right' }}>
            <Button onClick={onClose} disabled={submitting}>
              取消
            </Button>
            <Button type="primary" loading={submitting} onClick={() => void handleImportSubmit()}>
              提交导入
            </Button>
          </Space>
        }
      >
        <Space direction="vertical" size={16} style={{ width: '100%' }}>
          {validationError && <Alert type="error" showIcon message={validationError} />}
          <div>
            <Typography.Text strong style={{ display: 'block', marginBottom: 6 }}>
              目标目录路径（path）
            </Typography.Text>
            <Input
              value={importPath}
              onChange={(e) => setImportPath(e.target.value)}
              placeholder="/"
            />
          </div>
          <div>
            <Typography.Text strong style={{ display: 'block', marginBottom: 6 }}>
              卷 UUID（可选，留空传 null）
            </Typography.Text>
            <Input
              value={importVolume}
              onChange={(e) => setImportVolume(e.target.value)}
              placeholder="留空将发送 volume: null"
            />
          </div>
          <Space align="center">
            <Switch checked={mergeTapes} onChange={setMergeTapes} />
            <Typography.Text>合并磁带目录（merge_tapes）</Typography.Text>
          </Space>
        </Space>
      </Drawer>

      {/* Offline Drawer */}
      <Drawer
        open={action === 'offline'}
        onClose={onClose}
        width={480}
        destroyOnHidden
        title={
          <Space>
            <span>下线磁带（Offline）</span>
            <MonoText>{tape.barcode}</MonoText>
          </Space>
        }
        footer={
          <Space style={{ float: 'right' }}>
            <Button onClick={onClose} disabled={submitting}>
              取消
            </Button>
            <Button type="primary" loading={submitting} onClick={() => void handleOfflineSubmit()}>
              提交下线
            </Button>
          </Space>
        }
      >
        <Space direction="vertical" size={16} style={{ width: '100%' }}>
          {validationError && <Alert type="error" showIcon message={validationError} />}
          <Alert
            type="info"
            showIcon
            message="固定提交 patch.online = false"
            description="下线后该磁带不再接受常规挂载读写；如需重新上线请使用「上线 (Online)」操作。"
          />
          <div>
            <Typography.Text strong style={{ display: 'block', marginBottom: 6 }}>
              离线说明（offline_message，可选，最多 63 位 ASCII 字符）
            </Typography.Text>
            <Input
              maxLength={63}
              value={offlineMessage}
              onChange={(e) => setOfflineMessage(e.target.value)}
              placeholder="例如 maint_window"
            />
          </div>
        </Space>
      </Drawer>

      {/* Set Drawer */}
      <Drawer
        open={action === 'set'}
        onClose={onClose}
        width={480}
        destroyOnHidden
        title={
          <Space>
            <span>设置磁带属性（Set）</span>
            <MonoText>{tape.barcode}</MonoText>
          </Space>
        }
        footer={
          <Space style={{ float: 'right' }}>
            <Button onClick={onClose} disabled={submitting}>
              取消
            </Button>
            <Button type="primary" loading={submitting} onClick={() => void handleSetSubmit()}>
              提交属性设置
            </Button>
          </Space>
        }
      >
        <Space direction="vertical" size={16} style={{ width: '100%' }}>
          {validationError && <Alert type="error" showIcon message={validationError} />}
          <Space align="center">
            <Switch checked={patchBlacklisted} onChange={setPatchBlacklisted} />
            <Typography.Text>加入黑名单（blacklisted）</Typography.Text>
          </Space>
          <div>
            <Space align="center">
              <Switch checked={patchOffline} onChange={setPatchOffline} />
              <Typography.Text>同时置为离线（patch.online = false）</Typography.Text>
            </Space>
            <Typography.Text
              type="secondary"
              style={{ display: 'block', marginTop: 4, fontSize: 12 }}
            >
              注：ltfsd 禁止在 Set 中提交 online=true，重新上线请使用「上线 (Online)」。
            </Typography.Text>
          </div>
          <div>
            <Typography.Text strong style={{ display: 'block', marginBottom: 6 }}>
              离线说明（offline_message，可选）
            </Typography.Text>
            <Input
              maxLength={63}
              value={patchOfflineMessage}
              onChange={(e) => setPatchOfflineMessage(e.target.value)}
              placeholder="例如 bad_media"
            />
          </div>
        </Space>
      </Drawer>

      {/* Reclaim Drawer */}
      <Drawer
        open={action === 'reclaim'}
        onClose={onClose}
        width={480}
        destroyOnHidden
        title={
          <Space>
            <span>磁带回收（Reclaim）</span>
            <MonoText>{tape.barcode}</MonoText>
          </Space>
        }
        footer={
          <Space style={{ float: 'right' }}>
            <Button onClick={onClose} disabled={submitting}>
              取消
            </Button>
            <Button type="primary" danger loading={submitting} onClick={handleReclaimNext}>
              下一步：高危确认
            </Button>
          </Space>
        }
      >
        <Space direction="vertical" size={16} style={{ width: '100%' }}>
          {validationError && <Alert type="error" showIcon message={validationError} />}
          <Alert
            type="error"
            showIcon
            message="高危破坏性操作"
            description="磁带回收会将有效数据迁移至同池其他介质并在校验完成后不可逆地重新初始化源磁带，须通过强二次确认门禁（输入目标条码）。"
          />
          <Descriptions bordered size="small" column={1}>
            <Descriptions.Item label="目标条码">
              <MonoText>{tape.barcode}</MonoText>
            </Descriptions.Item>
            <Descriptions.Item label="所属存储池">
              <MonoText>{poolName ? `${poolName} (${poolId})` : poolId}</MonoText>
            </Descriptions.Item>
          </Descriptions>
          <Space align="center">
            <Switch checked={reclaimUnassign} onChange={setReclaimUnassign} />
            <Typography.Text>回收完成后自动退池（unassign）</Typography.Text>
          </Space>
        </Space>
      </Drawer>

      <DestructiveConfirmModal
        open={reclaimConfirmOpen}
        title="高危确认：执行磁带回收（Reclaim）"
        actionLabel="Reclaim（磁带回收与重新初始化）"
        librarySerial={librarySerial}
        targetLabel={`${tape.barcode}（存储池：${poolName ?? poolId ?? '-'}）`}
        impactSummary={`即将对存储池 ${poolName ?? poolId ?? '-'} 中的磁带 ${tape.barcode} 执行不可逆回收与重新初始化（confirm_format=true${reclaimUnassign ? '，完成后退池' : ''}）。请确认目标条码与存储池无误。`}
        requireTypedTarget={tape.barcode}
        loading={submitting}
        onCancel={() => setReclaimConfirmOpen(false)}
        onConfirm={handleReclaimConfirmed}
      />
    </>
  );
};
