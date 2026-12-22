import React, { useEffect, useState } from 'react';
import {
  Alert,
  Button,
  Descriptions,
  Divider,
  Drawer,
  Input,
  Space,
  Tag,
  Typography,
} from 'antd';
import { MonoText } from '@/components/MonoText';
import { StatusPill } from '@/components/StatusPill';
import type { StatusPillTone } from '@/components/StatusPill';
import { formatUserFacingError } from '@/services/http';
import {
  getLogicalLibraryActivationStatus,
  getLogicalLibraryChangeStatus,
} from '@/services/logicalLibrariesApi';
import type {
  LogicalLibraryActivationReceipt,
  LogicalLibraryChangeReceipt,
  LogicalLibraryRecord,
} from '@/services/logicalLibrariesApi';

export interface LogicalLibraryReceiptDrawerProps {
  open: boolean;
  librarySerial: string;
  namespace: string;
  logicalLibraries: LogicalLibraryRecord[];
  initialLogicalLibraryId?: string;
  initialOperation?: string;
  onClose: () => void;
}

function activationTone(status: string): StatusPillTone {
  const lower = status.toLowerCase();
  if (lower === 'enabled' || lower === 'succeeded' || lower === 'completed') {
    return 'ok';
  }
  if (lower === 'failed' || lower === 'error' || lower === 'blocked') {
    return 'error';
  }
  if (lower === 'pending' || lower === 'activating' || lower === 'running' || lower === 'in_progress') {
    return 'warning';
  }
  return 'neutral';
}

function activationLabel(status: string): string {
  const lower = status.toLowerCase();
  switch (lower) {
    case 'enabled':
      return '已启用';
    case 'succeeded':
    case 'completed':
      return '已完成';
    case 'failed':
    case 'error':
      return '失败';
    case 'blocked':
      return '已受阻';
    case 'pending':
    case 'activating':
    case 'running':
    case 'in_progress':
      return '执行中';
    default:
      return status;
  }
}

export const LogicalLibraryReceiptDrawer: React.FC<LogicalLibraryReceiptDrawerProps> = ({
  open,
  librarySerial,
  namespace,
  logicalLibraries,
  initialLogicalLibraryId,
  initialOperation,
  onClose,
}) => {
  const [logicalLibraryId, setLogicalLibraryId] = useState('');
  const [operationUuid, setOperationUuid] = useState('');
  const [loadingMode, setLoadingMode] = useState<'change' | 'activation' | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [changeReceipt, setChangeReceipt] = useState<LogicalLibraryChangeReceipt | null>(null);
  const [activationReceipt, setActivationReceipt] =
    useState<LogicalLibraryActivationReceipt | null>(null);

  useEffect(() => {
    if (!open) {
      return;
    }
    setLogicalLibraryId(initialLogicalLibraryId ?? '');
    setOperationUuid(initialOperation ?? '');
    setError(null);
    setChangeReceipt(null);
    setActivationReceipt(null);
  }, [open, initialLogicalLibraryId, initialOperation]);

  const handleQueryChange = async () => {
    const id = logicalLibraryId.trim();
    const op = operationUuid.trim();
    if (!id) {
      setError('查询变更回执需要提供逻辑带库 UUID');
      return;
    }
    if (!op) {
      setError('请输入操作 UUID');
      return;
    }
    setLoadingMode('change');
    setError(null);
    setChangeReceipt(null);
    try {
      const receipt = await getLogicalLibraryChangeStatus(librarySerial, namespace, id, op);
      setChangeReceipt(receipt);
    } catch (err) {
      setError(formatUserFacingError(err));
    } finally {
      setLoadingMode(null);
    }
  };

  const handleQueryActivation = async () => {
    const op = operationUuid.trim();
    if (!op) {
      setError('请输入操作 UUID');
      return;
    }
    setLoadingMode('activation');
    setError(null);
    setActivationReceipt(null);
    try {
      const receipt = await getLogicalLibraryActivationStatus(librarySerial, namespace, op);
      setActivationReceipt(receipt);
    } catch (err) {
      setError(formatUserFacingError(err));
    } finally {
      setLoadingMode(null);
    }
  };

  return (
    <Drawer
      title="逻辑带库变更回执与激活状态查询"
      width={620}
      open={open}
      onClose={onClose}
      destroyOnHidden
    >
      <Space direction="vertical" size={16} style={{ width: '100%' }}>
        <div>
          <label
            htmlFor="ll-receipt-id-input"
            style={{ display: 'block', marginBottom: 6, fontWeight: 500 }}
          >
            逻辑带库 UUID（查询变更回执必填）
          </label>
          <Input
            id="ll-receipt-id-input"
            aria-label="逻辑带库 UUID"
            value={logicalLibraryId}
            onChange={(e) => setLogicalLibraryId(e.target.value)}
            placeholder="输入规范 UUID（支持已删除逻辑带库的历史 UUID）"
          />
          {logicalLibraries.length > 0 && (
            <Space size={[6, 6]} wrap style={{ marginTop: 8 }}>
              <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                快捷选择：
              </Typography.Text>
              {logicalLibraries.map((ll) => (
                <Tag
                  key={ll.id}
                  style={{ cursor: 'pointer' }}
                  color={logicalLibraryId === ll.id ? 'blue' : undefined}
                  onClick={() => setLogicalLibraryId(ll.id)}
                >
                  {ll.name}
                </Tag>
              ))}
            </Space>
          )}
        </div>

        <div>
          <label
            htmlFor="ll-receipt-op-input"
            style={{ display: 'block', marginBottom: 6, fontWeight: 500 }}
          >
            操作 UUID
          </label>
          <Input
            id="ll-receipt-op-input"
            aria-label="操作 UUID"
            value={operationUuid}
            onChange={(e) => setOperationUuid(e.target.value)}
            placeholder="输入变更或激活操作 UUID"
          />
        </div>

        <Space>
          <Button
            type="primary"
            loading={loadingMode === 'change'}
            disabled={loadingMode !== null}
            onClick={() => {
              void handleQueryChange();
            }}
          >
            查询变更回执
          </Button>
          <Button
            loading={loadingMode === 'activation'}
            disabled={loadingMode !== null}
            onClick={() => {
              void handleQueryActivation();
            }}
          >
            查询激活状态
          </Button>
        </Space>

        {error && <Alert type="error" showIcon message="查询失败" description={error} />}

        {changeReceipt && (
          <>
            <Divider style={{ margin: '4px 0' }} />
            {!changeReceipt.logical_library ? (
              <Alert type="error" message="变更回执缺少逻辑带库信息，请核对原操作" />
            ) : <Descriptions bordered size="small" column={1} title="变更回执结果">
              <Descriptions.Item label="回执状态">
                <StatusPill tone={changeReceipt.deleted ? 'warning' : 'ok'}>
                  {changeReceipt.deleted ? '已删除' : '已生效'}
                </StatusPill>
              </Descriptions.Item>
              <Descriptions.Item label="操作编号">
                <MonoText copyable>{changeReceipt.operation}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="逻辑带库名称">
                {changeReceipt.logical_library.name}
              </Descriptions.Item>
              <Descriptions.Item label="逻辑带库 ID">
                <MonoText copyable>{changeReceipt.logical_library.id}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="修订号">
                <MonoText>{String(changeReceipt.logical_library.revision)}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="回执指纹">
                <MonoText copyable>{changeReceipt.fingerprint}</MonoText>
              </Descriptions.Item>
            </Descriptions>}
          </>
        )}

        {activationReceipt && (
          <>
            <Divider style={{ margin: '4px 0' }} />
            <Descriptions bordered size="small" column={1} title="激活状态结果">
              <Descriptions.Item label="激活状态">
                <StatusPill tone={activationTone(activationReceipt.status)}>
                  {activationLabel(activationReceipt.status)}
                </StatusPill>
              </Descriptions.Item>
              <Descriptions.Item label="操作编号">
                <MonoText copyable>{activationReceipt.operation}</MonoText>
              </Descriptions.Item>
              {activationReceipt.release && (
                <Descriptions.Item label="关联交还编号">
                  <MonoText copyable>{activationReceipt.release}</MonoText>
                </Descriptions.Item>
              )}
              {activationReceipt.plan_sha256 && (
                <Descriptions.Item label="计划摘要">
                  <MonoText copyable>{activationReceipt.plan_sha256}</MonoText>
                </Descriptions.Item>
              )}
              {activationReceipt.logical_library && (
                <Descriptions.Item label="目标逻辑带库">
                  {activationReceipt.logical_library.name}（修订号{' '}
                  {activationReceipt.logical_library.revision}）
                </Descriptions.Item>
              )}
            </Descriptions>
          </>
        )}
      </Space>
    </Drawer>
  );
};
