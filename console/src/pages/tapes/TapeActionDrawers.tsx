import React, { useEffect, useState } from 'react';
import {
  Alert,
  Button,
  Checkbox,
  Descriptions,
  Drawer,
  Input,
  Modal,
  Select,
  Space,
  Switch,
  Typography,
} from 'antd';
import { ExclamationCircleFilled } from '@ant-design/icons';
import { MonoText } from '@/components/MonoText';
import type { SubmitStatefulActionParams } from '@/services/pendingIntents';
import {
  buildAssignTapeMutation,
  buildImportTapeMutation,
  buildMoveTapeMutation,
  buildOfflineTapeMutation,
  buildOnlineTapeMutation,
  buildReclaimTapeMutation,
  buildSetTapeMutation,
  buildUnassignTapeMutation,
  buildValidateTapeMutation,
  resolveTapeLogicalLibraryId,
  resolveTapeLogicalLibraryName,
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
import { formatTapeLocation } from './TapeDetailDrawer';
import type { TapeActionType } from './TapeDetailDrawer';

export interface TapeActionDrawersProps {
  action: TapeActionType | null;
  tape: EnrichedTape | null;
  librarySerial: string | null;
  libraryDisplayName?: string | null;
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
  libraryDisplayName,
  namespace,
  epoch,
  logicalLibrary,
  pools,
  submitting,
  onClose,
  onSubmitMutation,
}) => {
  // Assign state (NEVER pre-select force_format)
  const [targetPool, setTargetPool] = useState<string>('');
  const [assignVolume, setAssignVolume] = useState<string>('');
  const [forceFormat, setForceFormat] = useState<boolean>(false);
  const [assignConfirmOpen, setAssignConfirmOpen] = useState<boolean>(false);
  const [assignAcknowledged, setAssignAcknowledged] = useState<boolean>(false);

  // Import state
  const [importPool, setImportPool] = useState<string>('');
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
  const [reclaimTypedBarcode, setReclaimTypedBarcode] = useState<string>('');
  const [reclaimAcknowledged, setReclaimAcknowledged] = useState<boolean>(false);

  const [validationError, setValidationError] = useState<string | null>(null);

  useEffect(() => {
    setValidationError(null);
    setAssignConfirmOpen(false);
    setAssignAcknowledged(false);
    setReclaimConfirmOpen(false);
    setReclaimTypedBarcode('');
    setReclaimAcknowledged(false);
    if (!tape || !action) {
      return;
    }
    const existingPoolId = resolveTapePoolId(tape);
    const existingVol = resolveTapeVolumeUuid(tape);

    if (action === 'assign') {
      setTargetPool(existingPoolId ?? pools[0]?.id ?? '');
      setAssignVolume('');
      setForceFormat(false);
    } else if (action === 'import') {
      setImportPool(existingPoolId ?? pools[0]?.id ?? '');
      setImportPath('/');
      setMergeTapes(false);
      setImportVolume(existingVol ?? '');
    } else if (action === 'offline') {
      setOfflineMessage(tape.offline_message ?? tape.assignment?.offline_message ?? '');
    } else if (action === 'set') {
      setPatchBlacklisted(Boolean(tape.blacklisted ?? tape.assignment?.blacklisted));
      setPatchOffline(false);
      setPatchOfflineMessage(tape.offline_message ?? tape.assignment?.offline_message ?? '');
    } else if (action === 'reclaim') {
      setReclaimUnassign(false);
    }
  }, [action, tape, pools]);

  if (!tape || !action || !librarySerial || !namespace) {
    return null;
  }

  const libLabel = libraryDisplayName || librarySerial;
  const poolId = resolveTapePoolId(tape);
  const poolName = resolveTapePoolName(tape);
  const volumeUuid = resolveTapeVolumeUuid(tape);
  const revision = resolveTapeRevision(tape);
  const isPooled = Boolean(poolId);
  const tapeLogicalLibName = resolveTapeLogicalLibraryName(tape);
  const tapeLogicalLibId = resolveTapeLogicalLibraryId(tape);
  const currentLocationText = formatTapeLocation(tape);

  const selectedPoolObj = pools.find((p) => p.id === targetPool);
  const selectedPoolDisplay = selectedPoolObj
    ? `${selectedPoolObj.name} (${selectedPoolObj.id})`
    : targetPool || '—';

  const requireContextReady = (): number | null => {
    if (epoch === null) {
      setValidationError('当前物理带库操作环境尚未就绪，请稍候刷新后重试');
      return null;
    }
    return epoch;
  };

  const handleMoveConfirmed = async (destination: TapeDestination) => {
    const activeEpoch = requireContextReady();
    if (activeEpoch === null) {
      return;
    }
    if (isPooled && revision === null) {
      setValidationError('当前已分池磁带缺少最新状态版本，请刷新后重试');
      return;
    }
    const verifiedScope = tapeLogicalLibId ?? pools.find((p) => p.id === poolId)?.logical_library_id;
    if (logicalLibrary && verifiedScope !== logicalLibrary) {
      setValidationError('无法核对磁带的逻辑带库归属，请刷新后重试');
      return;
    }
    setValidationError(null);
    const spec = buildMoveTapeMutation({
      serial: librarySerial,
      namespace,
      epoch: activeEpoch,
      barcode: tape.barcode,
      source: tape.address,
      destination,
      pool: poolId,
      volume: isPooled ? volumeUuid : null,
      revision: isPooled ? revision : null,
      logicalLibrary: verifiedScope ?? undefined,
    });
    await onSubmitMutation(spec);
    onClose();
  };

  const handleAssignNext = () => {
    if (requireContextReady() === null) {
      return;
    }
    if (!targetPool.trim()) {
      setValidationError('请选择目标磁带池');
      return;
    }
    if (isPooled && targetPool.trim() !== poolId) {
      setValidationError('已分池磁带重新初始化仅支持保留原磁带池；如需更换池，请先执行「取消分配」');
      return;
    }
    setValidationError(null);
    setAssignAcknowledged(false);
    setAssignConfirmOpen(true);
  };

  const handleAssignConfirmed = async () => {
    const activeEpoch = requireContextReady();
    if (activeEpoch === null) {
      setAssignConfirmOpen(false);
      return;
    }
    const effectiveTargetPool = isPooled && poolId ? poolId : targetPool.trim();
    const scope = tapeLogicalLibId ?? logicalLibrary;
    if (!isPooled && !pools.some((pool) => pool.id === effectiveTargetPool &&
        (pool.logical_library_id ?? undefined) === scope)) {
      setAssignConfirmOpen(false);
      setValidationError('目标磁带池与当前逻辑带库范围不符，请刷新后重选');
      return;
    }
    const spec = buildAssignTapeMutation({
      serial: librarySerial,
      namespace,
      epoch: activeEpoch,
      barcode: tape.barcode,
      targetPool: effectiveTargetPool,
      currentPool: poolId,
      volume: assignVolume.trim() || undefined,
      forceFormat,
      logicalLibrary: tapeLogicalLibId ?? logicalLibrary,
    });
    try {
      await onSubmitMutation(spec);
      onClose();
    } finally {
      setAssignConfirmOpen(false);
    }
  };

  const handleUnassignConfirmed = async () => {
    const activeEpoch = requireContextReady();
    if (activeEpoch === null) {
      return;
    }
    if (!poolId || !volumeUuid || revision === null) {
      setValidationError('当前磁带缺少归属记录或版本信息，无法执行取消分配');
      return;
    }
    setValidationError(null);
    const spec = buildUnassignTapeMutation({
      serial: librarySerial,
      namespace,
      epoch: activeEpoch,
      barcode: tape.barcode,
      pool: poolId,
      volume: volumeUuid,
      revision,
      logicalLibrary: tapeLogicalLibId ?? logicalLibrary,
    });
    await onSubmitMutation(spec);
    onClose();
  };

  const handleImportSubmit = async () => {
    const activeEpoch = requireContextReady();
    if (activeEpoch === null) {
      return;
    }
    const effectivePool = poolId ?? importPool.trim();
    if (!effectivePool) {
      setValidationError('请选择要导入到的目标磁带池');
      return;
    }
    setValidationError(null);
    const scope = tapeLogicalLibId ?? logicalLibrary;
    if (!poolId && !pools.some((pool) => pool.id === effectivePool &&
        (pool.logical_library_id ?? undefined) === scope)) {
      setValidationError('目标磁带池与当前逻辑带库范围不符，请刷新后重选');
      return;
    }
    const spec = buildImportTapeMutation({
      serial: librarySerial,
      namespace,
      epoch: activeEpoch,
      barcode: tape.barcode,
      pool: effectivePool,
      volume: importVolume.trim() || null,
      path: importPath.trim() || '/',
      mergeTapes,
      logicalLibrary: tapeLogicalLibId ?? logicalLibrary,
    });
    await onSubmitMutation(spec);
    onClose();
  };

  const handleOnlineConfirmed = async () => {
    const activeEpoch = requireContextReady();
    if (activeEpoch === null) {
      return;
    }
    if (!poolId || !volumeUuid || revision === null) {
      setValidationError('上线操作仅支持已分池且状态完整的磁带');
      return;
    }
    setValidationError(null);
    const spec = buildOnlineTapeMutation({
      serial: librarySerial,
      namespace,
      epoch: activeEpoch,
      barcode: tape.barcode,
      pool: poolId,
      volume: volumeUuid,
      revision,
      logicalLibrary: tapeLogicalLibId ?? logicalLibrary,
    });
    await onSubmitMutation(spec);
    onClose();
  };

  const handleOfflineSubmit = async () => {
    const activeEpoch = requireContextReady();
    if (activeEpoch === null) {
      return;
    }
    if (!poolId || !volumeUuid || revision === null) {
      setValidationError('下线操作仅支持已分池且状态完整的磁带');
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
      logicalLibrary: tapeLogicalLibId ?? logicalLibrary,
    });
    await onSubmitMutation(spec);
    onClose();
  };

  const handleSetSubmit = async () => {
    const activeEpoch = requireContextReady();
    if (activeEpoch === null) {
      return;
    }
    if (!poolId || !volumeUuid || revision === null) {
      setValidationError('黑名单与状态设置仅支持已分池且状态完整的磁带');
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
      logicalLibrary: tapeLogicalLibId ?? logicalLibrary,
    });
    await onSubmitMutation(spec);
    onClose();
  };

  const handleValidateConfirmed = async () => {
    const activeEpoch = requireContextReady();
    if (activeEpoch === null) {
      return;
    }
    if (!poolId || !volumeUuid || revision === null) {
      setValidationError('校验磁带仅支持已分池且状态完整的磁带');
      return;
    }
    setValidationError(null);
    const spec = buildValidateTapeMutation({
      serial: librarySerial,
      namespace,
      epoch: activeEpoch,
      barcode: tape.barcode,
      pool: poolId,
      volume: volumeUuid,
      revision,
      logicalLibrary: tapeLogicalLibId ?? logicalLibrary,
    });
    await onSubmitMutation(spec);
    onClose();
  };

  const handleReclaimNext = () => {
    if (requireContextReady() === null) {
      return;
    }
    if (!poolId || !volumeUuid || revision === null) {
      setValidationError('空间回收仅支持已分池且状态完整的磁带');
      return;
    }
    setValidationError(null);
    setReclaimTypedBarcode('');
    setReclaimAcknowledged(false);
    setReclaimConfirmOpen(true);
  };

  const handleReclaimConfirmed = async () => {
    const activeEpoch = requireContextReady();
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
      logicalLibrary: tapeLogicalLibId ?? logicalLibrary,
    });
    try {
      await onSubmitMutation(spec);
      onClose();
    } finally {
      setReclaimConfirmOpen(false);
    }
  };

  const canConfirmReclaim =
    reclaimAcknowledged && reclaimTypedBarcode.trim() === tape.barcode.trim();

  return (
    <>
      {/* Move to Shared I/E Confirmation Modal */}
      <Modal
        open={action === 'move_ie'}
        title={`移至运维槽位：${tape.barcode}`}
        okText="确认移动"
        cancelText="取消"
        confirmLoading={submitting}
        okButtonProps={{ disabled: submitting }}
        cancelButtonProps={{ disabled: submitting }}
        onOk={() => void handleMoveConfirmed('ieslot')}
        onCancel={onClose}
        destroyOnHidden
      >
        <Space direction="vertical" size={14} style={{ width: '100%' }}>
          {validationError && <Alert type="error" showIcon message={validationError} />}
          <Alert
            type="info"
            showIcon
            message={`从${currentLocationText}移至${libLabel}的运维槽位`}
            description="移至运维槽位仅代表介质位置变化，不代表已由人员取出，也不会改变磁带的磁带池或逻辑带库归属。"
          />
          <Descriptions bordered size="small" column={1}>
            <Descriptions.Item label="物理带库">{libLabel}</Descriptions.Item>
            <Descriptions.Item label="磁带条码">
              <MonoText>{tape.barcode}</MonoText>
            </Descriptions.Item>
            <Descriptions.Item label="所属逻辑带库">
              {tapeLogicalLibName ?? tapeLogicalLibId ?? '物理库直管 / 未划分'}
            </Descriptions.Item>
            <Descriptions.Item label="所属磁带池">
              {isPooled ? `${poolName ?? '—'} (${poolId})` : '未分池'}
            </Descriptions.Item>
            <Descriptions.Item label="当前位置">{currentLocationText}</Descriptions.Item>
            <Descriptions.Item label="目标位置">本库运维槽位</Descriptions.Item>
          </Descriptions>
        </Space>
      </Modal>

      {/* Move to Home Slot Confirmation Modal */}
      <Modal
        open={action === 'move_home'}
        title={`移回归位槽：${tape.barcode}`}
        okText="确认移动"
        cancelText="取消"
        confirmLoading={submitting}
        okButtonProps={{ disabled: submitting }}
        cancelButtonProps={{ disabled: submitting }}
        onOk={() => void handleMoveConfirmed('homeslot')}
        onCancel={onClose}
        destroyOnHidden
      >
        <Space direction="vertical" size={14} style={{ width: '100%' }}>
          {validationError && <Alert type="error" showIcon message={validationError} />}
          <Alert
            type="info"
            showIcon
            message={`从${currentLocationText}移至${libLabel}的原归位槽`}
            description="移回归位槽时将核对原归位槽及所属逻辑带库范围，完成后不会改变原有数据与分池归属。"
          />
          <Descriptions bordered size="small" column={1}>
            <Descriptions.Item label="物理带库">{libLabel}</Descriptions.Item>
            <Descriptions.Item label="磁带条码">
              <MonoText>{tape.barcode}</MonoText>
            </Descriptions.Item>
            <Descriptions.Item label="所属逻辑带库">
              {tapeLogicalLibName ?? tapeLogicalLibId ?? '物理库直管 / 未划分'}
            </Descriptions.Item>
            <Descriptions.Item label="所属磁带池">
              {isPooled ? `${poolName ?? '—'} (${poolId})` : '未分池'}
            </Descriptions.Item>
            <Descriptions.Item label="当前位置">{currentLocationText}</Descriptions.Item>
            <Descriptions.Item label="目标位置">原归位槽</Descriptions.Item>
          </Descriptions>
        </Space>
      </Modal>

      {/* Assign (初始化并分配) Drawer */}
      <Drawer
        open={action === 'assign'}
        onClose={onClose}
        width={520}
        destroyOnHidden
        title={
          <Space>
            <span>初始化并分配</span>
            <MonoText>{tape.barcode}</MonoText>
          </Space>
        }
        footer={
          <Space style={{ float: 'right' }}>
            <Button onClick={onClose} disabled={submitting}>
              取消
            </Button>
            <Button type="primary" danger loading={submitting} onClick={handleAssignNext}>
              下一步：确认初始化并分配
            </Button>
          </Space>
        }
      >
        <Space direction="vertical" size={16} style={{ width: '100%' }}>
          {validationError && <Alert type="error" showIcon message={validationError} />}
          <Alert
            type="warning"
            showIcon
            message="此操作涉及格式化，将清除磁带上的原有数据"
            description="如需保留磁带上已有的 LTFS 数据，请取消并使用「导入已有数据」。"
          />
          <Descriptions bordered size="small" column={1}>
            <Descriptions.Item label="物理带库">{libLabel}</Descriptions.Item>
            <Descriptions.Item label="磁带条码">
              <MonoText>{tape.barcode}</MonoText>
            </Descriptions.Item>
          </Descriptions>

          <div>
            <Typography.Text strong style={{ display: 'block', marginBottom: 6 }}>
              目标磁带池
            </Typography.Text>
            {pools.length > 0 ? (
              <Select
                aria-label="选择目标磁带池"
                style={{ width: '100%' }}
                value={targetPool || undefined}
                disabled={isPooled}
                onChange={(val) => setTargetPool(val)}
                placeholder="请选择目标磁带池"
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
                placeholder="请输入目标磁带池 UUID"
              />
            )}
            {isPooled && (
              <Typography.Text
                type="secondary"
                style={{ display: 'block', marginTop: 4, fontSize: 12 }}
              >
                已分池磁带重新初始化已锁定为当前磁带池；如需更换池，请先执行「取消分配」。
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
              placeholder="留空由系统自动生成标准 UUID"
            />
          </div>

          <div>
            <Checkbox
              checked={forceFormat}
              onChange={(e) => setForceFormat(e.target.checked)}
            >
              强制格式化已有卷介质（默认关闭，勾选将强制覆盖介质上已有卷标与数据）
            </Checkbox>
          </div>
        </Space>
      </Drawer>

      {/* Assign Confirmation Modal */}
      <Modal
        open={assignConfirmOpen}
        title={
          <Space>
            <ExclamationCircleFilled style={{ color: '#ce1126' }} />
            <span>确认初始化并分配</span>
          </Space>
        }
        okText="确认初始化并分配"
        cancelText="取消"
        okButtonProps={{
          danger: true,
          disabled: !assignAcknowledged,
          loading: submitting,
        }}
        cancelButtonProps={{ disabled: submitting }}
        onOk={() => {
          if (assignAcknowledged) {
            void handleAssignConfirmed();
          }
        }}
        onCancel={() => setAssignConfirmOpen(false)}
        destroyOnHidden
        maskClosable={!submitting}
      >
        <Space direction="vertical" size={14} style={{ width: '100%' }}>
          <Alert
            type="error"
            showIcon
            message="数据影响警告"
            description={`即将初始化磁带 ${tape.barcode} 并分配至磁带池 ${selectedPoolDisplay}${forceFormat ? '（已勾选强制格式化，将强制覆盖介质上已有数据）' : ''}。格式化将不可逆地清空磁带原有内容。`}
          />
          <Descriptions bordered size="small" column={1}>
            <Descriptions.Item label="物理带库">{libLabel}</Descriptions.Item>
            <Descriptions.Item label="磁带条码">
              <MonoText>{tape.barcode}</MonoText>
            </Descriptions.Item>
            <Descriptions.Item label="目标磁带池">{selectedPoolDisplay}</Descriptions.Item>
            <Descriptions.Item label="强制格式化">
              {forceFormat ? '是（强制覆盖已有数据）' : '否'}
            </Descriptions.Item>
          </Descriptions>
          <Checkbox
            checked={assignAcknowledged}
            onChange={(e) => setAssignAcknowledged(e.target.checked)}
            disabled={submitting}
          >
            我已确认目标物理带库、条码及磁带池无误，并了解初始化将清除磁带原有数据
          </Checkbox>
        </Space>
      </Modal>

      {/* Unassign (取消分配) Confirmation Modal */}
      <Modal
        open={action === 'unassign'}
        title={`取消分配：${tape.barcode}`}
        okText="确认取消分配"
        cancelText="取消"
        confirmLoading={submitting}
        onOk={() => void handleUnassignConfirmed()}
        onCancel={onClose}
        destroyOnHidden
      >
        <Space direction="vertical" size={14} style={{ width: '100%' }}>
          {validationError && <Alert type="error" showIcon message={validationError} />}
          <Alert
            type="info"
            showIcon
            message="解除归属不会擦除介质"
            description="取消分配仅将磁带从当前磁带池移出为未分池状态，不会格式化或擦除磁带上的数据；若磁带仍存在活动引用，操作将被阻止并展示受阻原因。"
          />
          <Descriptions bordered size="small" column={1}>
            <Descriptions.Item label="物理带库">{libLabel}</Descriptions.Item>
            <Descriptions.Item label="磁带条码">
              <MonoText>{tape.barcode}</MonoText>
            </Descriptions.Item>
            <Descriptions.Item label="当前磁带池">
              {poolName ? `${poolName} (${poolId})` : poolId}
            </Descriptions.Item>
          </Descriptions>
        </Space>
      </Modal>

      {/* Import (导入已有数据) Drawer */}
      <Drawer
        open={action === 'import'}
        onClose={onClose}
        width={500}
        destroyOnHidden
        title={
          <Space>
            <span>导入已有数据</span>
            <MonoText>{tape.barcode}</MonoText>
          </Space>
        }
        footer={
          <Space style={{ float: 'right' }}>
            <Button onClick={onClose} disabled={submitting}>
              取消
            </Button>
            <Button type="primary" loading={submitting} onClick={() => void handleImportSubmit()}>
              确认导入已有数据
            </Button>
          </Space>
        }
      >
        <Space direction="vertical" size={16} style={{ width: '100%' }}>
          {validationError && <Alert type="error" showIcon message={validationError} />}
          <Alert
            type="info"
            showIcon
            message="保留原数据，不会格式化介质"
            description="导入操作将读取磁带上已有的 LTFS 索引或刷新目录记录，完整保留原有数据，不执行格式化。"
          />
          <Descriptions bordered size="small" column={1}>
            <Descriptions.Item label="物理带库">{libLabel}</Descriptions.Item>
            <Descriptions.Item label="磁带条码">
              <MonoText>{tape.barcode}</MonoText>
            </Descriptions.Item>
          </Descriptions>

          {!isPooled && (
            <div>
              <Typography.Text strong style={{ display: 'block', marginBottom: 6 }}>
                目标磁带池
              </Typography.Text>
              {pools.length > 0 ? (
                <Select
                  aria-label="选择导入目标磁带池"
                  style={{ width: '100%' }}
                  value={importPool || undefined}
                  onChange={(val) => setImportPool(val)}
                  placeholder="请选择目标磁带池"
                  options={pools.map((p) => ({
                    value: p.id,
                    label: `${p.name} (${p.id})`,
                  }))}
                />
              ) : (
                <Input
                  value={importPool}
                  onChange={(e) => setImportPool(e.target.value)}
                  placeholder="请输入目标磁带池 UUID"
                />
              )}
            </div>
          )}

          <div>
            <Typography.Text strong style={{ display: 'block', marginBottom: 6 }}>
              导入目录路径
            </Typography.Text>
            <Input
              value={importPath}
              onChange={(e) => setImportPath(e.target.value)}
              placeholder="/"
            />
          </div>
          <div>
            <Typography.Text strong style={{ display: 'block', marginBottom: 6 }}>
              卷 UUID（可选，留空自动识别）
            </Typography.Text>
            <Input
              value={importVolume}
              onChange={(e) => setImportVolume(e.target.value)}
              placeholder="留空由系统按介质卷标识别"
            />
          </div>
          <Space align="center">
            <Switch checked={mergeTapes} onChange={setMergeTapes} />
            <Typography.Text>合并已有磁带目录</Typography.Text>
          </Space>
        </Space>
      </Drawer>

      {/* Online Confirmation Modal */}
      <Modal
        open={action === 'online'}
        title={`上线磁带：${tape.barcode}`}
        okText="确认上线"
        cancelText="取消"
        confirmLoading={submitting}
        onOk={() => void handleOnlineConfirmed()}
        onCancel={onClose}
        destroyOnHidden
      >
        <Space direction="vertical" size={14} style={{ width: '100%' }}>
          {validationError && <Alert type="error" showIcon message={validationError} />}
          <Alert
            type="info"
            showIcon
            message="上线可能包含实际装带验证"
            description="上线操作会将磁带恢复为可挂载状态，过程中可能需要将磁带装入驱动器完成验证。"
          />
          <Descriptions bordered size="small" column={1}>
            <Descriptions.Item label="物理带库">{libLabel}</Descriptions.Item>
            <Descriptions.Item label="磁带条码">
              <MonoText>{tape.barcode}</MonoText>
            </Descriptions.Item>
            <Descriptions.Item label="所属磁带池">
              {poolName ? `${poolName} (${poolId})` : poolId}
            </Descriptions.Item>
            <Descriptions.Item label="当前离线原因">
              {tape.offline_message ?? tape.assignment?.offline_message ?? '—'}
            </Descriptions.Item>
          </Descriptions>
        </Space>
      </Modal>

      {/* Offline Drawer */}
      <Drawer
        open={action === 'offline'}
        onClose={onClose}
        width={480}
        destroyOnHidden
        title={
          <Space>
            <span>下线磁带</span>
            <MonoText>{tape.barcode}</MonoText>
          </Space>
        }
        footer={
          <Space style={{ float: 'right' }}>
            <Button onClick={onClose} disabled={submitting}>
              取消
            </Button>
            <Button type="primary" loading={submitting} onClick={() => void handleOfflineSubmit()}>
              确认下线
            </Button>
          </Space>
        }
      >
        <Space direction="vertical" size={16} style={{ width: '100%' }}>
          {validationError && <Alert type="error" showIcon message={validationError} />}
          <Alert
            type="info"
            showIcon
            message="下线后将暂停常规挂载读写"
            description="下线仅停止该磁带的常规读写调度，不会删除已有数据；后续可通过「上线」操作恢复。"
          />
          <Descriptions bordered size="small" column={1}>
            <Descriptions.Item label="物理带库">{libLabel}</Descriptions.Item>
            <Descriptions.Item label="磁带条码">
              <MonoText>{tape.barcode}</MonoText>
            </Descriptions.Item>
            <Descriptions.Item label="当前离线原因">
              {tape.offline_message ?? tape.assignment?.offline_message ?? '—'}
            </Descriptions.Item>
          </Descriptions>
          <div>
            <Typography.Text strong style={{ display: 'block', marginBottom: 6 }}>
              离线原因（可选，最多 63 个字符）
            </Typography.Text>
            <Input
              maxLength={63}
              value={offlineMessage}
              onChange={(e) => setOfflineMessage(e.target.value)}
              placeholder="例如：计划维护"
            />
          </div>
        </Space>
      </Drawer>

      {/* Set (黑名单与属性) Drawer */}
      <Drawer
        open={action === 'set'}
        onClose={onClose}
        width={480}
        destroyOnHidden
        title={
          <Space>
            <span>黑名单与状态设置</span>
            <MonoText>{tape.barcode}</MonoText>
          </Space>
        }
        footer={
          <Space style={{ float: 'right' }}>
            <Button onClick={onClose} disabled={submitting}>
              取消
            </Button>
            <Button type="primary" loading={submitting} onClick={() => void handleSetSubmit()}>
              确认更新属性
            </Button>
          </Space>
        }
      >
        <Space direction="vertical" size={16} style={{ width: '100%' }}>
          {validationError && <Alert type="error" showIcon message={validationError} />}
          <Descriptions bordered size="small" column={1}>
            <Descriptions.Item label="物理带库">{libLabel}</Descriptions.Item>
            <Descriptions.Item label="磁带条码">
              <MonoText>{tape.barcode}</MonoText>
            </Descriptions.Item>
            <Descriptions.Item label="当前黑名单状态">
              {tape.blacklisted || tape.assignment?.blacklisted ? '已拉黑' : '正常'}
            </Descriptions.Item>
          </Descriptions>
          <Space align="center">
            <Switch checked={patchBlacklisted} onChange={setPatchBlacklisted} />
            <Typography.Text>加入黑名单</Typography.Text>
          </Space>
          <div>
            <Space align="center">
              <Switch checked={patchOffline} onChange={setPatchOffline} />
              <Typography.Text>同时置为离线状态</Typography.Text>
            </Space>
            <Typography.Text
              type="secondary"
              style={{ display: 'block', marginTop: 4, fontSize: 12 }}
            >
              如需将离线磁带恢复为在线，请使用「上线」操作。
            </Typography.Text>
          </div>
          <div>
            <Typography.Text strong style={{ display: 'block', marginBottom: 6 }}>
              禁用或离线原因（可选）
            </Typography.Text>
            <Input
              maxLength={63}
              value={patchOfflineMessage}
              onChange={(e) => setPatchOfflineMessage(e.target.value)}
              placeholder="例如：介质读写异常"
            />
          </div>
        </Space>
      </Drawer>

      {/* Validate Confirmation Modal */}
      <Modal
        open={action === 'validate'}
        title={`校验磁带：${tape.barcode}`}
        okText="确认校验"
        cancelText="取消"
        confirmLoading={submitting}
        onOk={() => void handleValidateConfirmed()}
        onCancel={onClose}
        destroyOnHidden
      >
        <Space direction="vertical" size={14} style={{ width: '100%' }}>
          {validationError && <Alert type="error" showIcon message={validationError} />}
          <Alert
            type="info"
            showIcon
            message="仅检查标签、索引与卷结构，不承诺完整文件正文校验"
            description="校验任务会核对磁带卷标、LTFS 索引与基本结构完整性，但不会逐字节读取并校验全部文件正文内容。"
          />
          <Descriptions bordered size="small" column={1}>
            <Descriptions.Item label="物理带库">{libLabel}</Descriptions.Item>
            <Descriptions.Item label="磁带条码">
              <MonoText>{tape.barcode}</MonoText>
            </Descriptions.Item>
            <Descriptions.Item label="所属磁带池">
              {poolName ? `${poolName} (${poolId})` : poolId}
            </Descriptions.Item>
          </Descriptions>
        </Space>
      </Modal>

      {/* Reclaim (空间回收) Drawer */}
      <Drawer
        open={action === 'reclaim'}
        onClose={onClose}
        width={500}
        destroyOnHidden
        title={
          <Space>
            <span>空间回收</span>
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
            message="高危操作：空间回收将重新初始化源磁带"
            description="系统将先迁移并校验该磁带上的有效数据，待条件满足后不可逆地重新初始化源带以释放空间。若当前缺少可用驱动器或目标磁带，任务将进入等待并展示等待原因。"
          />
          <Descriptions bordered size="small" column={1}>
            <Descriptions.Item label="物理带库">{libLabel}</Descriptions.Item>
            <Descriptions.Item label="磁带条码">
              <MonoText>{tape.barcode}</MonoText>
            </Descriptions.Item>
            <Descriptions.Item label="所属磁带池">
              {poolName ? `${poolName} (${poolId})` : poolId}
            </Descriptions.Item>
          </Descriptions>
          <Space align="center">
            <Switch checked={reclaimUnassign} onChange={setReclaimUnassign} />
            <Typography.Text>回收完成后自动取消分配（移出当前磁带池）</Typography.Text>
          </Space>
        </Space>
      </Drawer>

      {/* Reclaim High-Risk Confirmation Modal */}
      <Modal
        open={reclaimConfirmOpen}
        title={
          <Space>
            <ExclamationCircleFilled style={{ color: '#ce1126' }} />
            <span>高危确认：确认空间回收</span>
          </Space>
        }
        okText="确认空间回收"
        cancelText="取消"
        okButtonProps={{
          danger: true,
          disabled: !canConfirmReclaim,
          loading: submitting,
        }}
        cancelButtonProps={{ disabled: submitting }}
        onOk={() => {
          if (canConfirmReclaim) {
            void handleReclaimConfirmed();
          }
        }}
        onCancel={() => setReclaimConfirmOpen(false)}
        destroyOnHidden
        maskClosable={!submitting}
      >
        <Space direction="vertical" size={14} style={{ width: '100%' }}>
          <Alert
            type="error"
            showIcon
            message="不可逆重新初始化警告"
            description={`即将对磁带池 ${poolName ?? poolId ?? '—'} 中的磁带 ${tape.barcode} 执行空间回收：迁移并校验有效数据后重新初始化源带${reclaimUnassign ? '，完成后自动取消分配' : ''}。`}
          />
          <Descriptions bordered size="small" column={1}>
            <Descriptions.Item label="物理带库">{libLabel}</Descriptions.Item>
            <Descriptions.Item label="磁带条码">
              <MonoText>{tape.barcode}</MonoText>
            </Descriptions.Item>
            <Descriptions.Item label="所属磁带池">
              {poolName ? `${poolName} (${poolId})` : poolId}
            </Descriptions.Item>
          </Descriptions>
          <div>
            <Typography.Text style={{ display: 'block', marginBottom: 6 }}>
              请输入磁带条码 <MonoText>{tape.barcode}</MonoText> 以确认执行空间回收：
            </Typography.Text>
            <Input
              aria-label="输入条码确认空间回收"
              value={reclaimTypedBarcode}
              onChange={(e) => setReclaimTypedBarcode(e.target.value)}
              placeholder={`请输入 ${tape.barcode} 以确认`}
              disabled={submitting}
              autoComplete="off"
            />
          </div>
          <Checkbox
            checked={reclaimAcknowledged}
            onChange={(e) => setReclaimAcknowledged(e.target.checked)}
            disabled={submitting}
          >
            我已确认目标条码无误，并了解空间回收将在校验后重新初始化源磁带
          </Checkbox>
        </Space>
      </Modal>
    </>
  );
};
