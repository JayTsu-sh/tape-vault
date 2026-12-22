import React, { useEffect, useState } from 'react';
import { Alert, Checkbox, Descriptions, Input, Modal, Space, Typography } from 'antd';
import { ExclamationCircleFilled } from '@ant-design/icons';
import { MonoText } from './MonoText';

export interface DestructiveConfirmModalProps {
  open: boolean;
  title: string;
  actionLabel: string;
  librarySerial: string;
  targetLabel: string;
  impactSummary: string;
  requireTypedTarget?: string;
  onConfirm: () => void | Promise<void>;
  onCancel: () => void;
  loading?: boolean;
}

export const DestructiveConfirmModal: React.FC<DestructiveConfirmModalProps> = ({
  open,
  title,
  actionLabel,
  librarySerial,
  targetLabel,
  impactSummary,
  requireTypedTarget,
  onConfirm,
  onCancel,
  loading = false,
}) => {
  const [acknowledged, setAcknowledged] = useState(false);
  const [typedValue, setTypedValue] = useState('');

  useEffect(() => {
    if (!open) {
      setAcknowledged(false);
      setTypedValue('');
    }
  }, [open]);

  const targetMatches =
    !requireTypedTarget || typedValue.trim() === requireTypedTarget.trim();
  const canConfirm = acknowledged && targetMatches;

  return (
    <Modal
      open={open}
      title={
        <Space>
          <ExclamationCircleFilled style={{ color: '#ce1126' }} />
          <span>{title}</span>
        </Space>
      }
      okText="确认执行"
      cancelText="取消"
      okButtonProps={{
        danger: true,
        disabled: !canConfirm,
        loading,
      }}
      cancelButtonProps={{ disabled: loading }}
      onOk={() => {
        if (canConfirm) {
          void onConfirm();
        }
      }}
      onCancel={onCancel}
      destroyOnHidden
      maskClosable={!loading}
    >
      <Space direction="vertical" size={14} style={{ width: '100%' }}>
        <Alert type="error" showIcon message="高危操作警告" description={impactSummary} />

        <Descriptions bordered size="small" column={1}>
          <Descriptions.Item label="操作类型">{actionLabel}</Descriptions.Item>
          <Descriptions.Item label="目标物理带库">
            <MonoText>{librarySerial}</MonoText>
          </Descriptions.Item>
          <Descriptions.Item label="目标对象">
            <MonoText>{targetLabel}</MonoText>
          </Descriptions.Item>
        </Descriptions>

        {requireTypedTarget && (
          <div>
            <Typography.Text style={{ display: 'block', marginBottom: 6 }}>
              请输入目标标识 <MonoText>{requireTypedTarget}</MonoText> 以确认继续：
            </Typography.Text>
            <Input
              value={typedValue}
              onChange={(e) => setTypedValue(e.target.value)}
              placeholder={`请输入 ${requireTypedTarget} 以确认`}
              disabled={loading}
              autoComplete="off"
            />
          </div>
        )}

        <Checkbox
          checked={acknowledged}
          onChange={(e) => setAcknowledged(e.target.checked)}
          disabled={loading}
        >
          我已充分了解上述不可逆影响，并确认执行此操作
        </Checkbox>
      </Space>
    </Modal>
  );
};
