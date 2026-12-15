import React, { useEffect, useMemo, useState } from 'react';
import {
  Alert,
  Button,
  Descriptions,
  Drawer,
  Form,
  Input,
  Select,
  Space,
  Typography,
  message,
} from 'antd';
import { MonoText } from '@/components/MonoText';
import { useTaskTracker } from '@/context/TaskTrackerContext';
import { ApiError } from '@/services/http';
import {
  buildCreateLogicalLibraryAction,
  buildReplaceLogicalLibraryAction,
} from '@/services/logicalLibrariesApi';
import type {
  CreateLogicalLibraryResponse,
  LogicalLibraryChangeReceipt,
  LogicalLibraryRecord,
  LogicalLibraryResources,
} from '@/services/logicalLibrariesApi';
import { generateOperationUuid } from '@/services/tasksApi';

export interface LogicalLibraryFormDrawerProps {
  open: boolean;
  mode: 'create' | 'edit';
  librarySerial: string;
  namespace: string;
  editingRecord: LogicalLibraryRecord | null;
  unallocatedResources: LogicalLibraryResources | null;
  onClose: () => void;
  onSuccess: (info?: { operation: string; logicalLibraryId: string }) => void;
}

interface FormValues {
  name: string;
  drives: string[];
  storage_slots: number[];
  ie_slots: number[];
}

function formatApiError(err: unknown): string {
  if (err instanceof ApiError) {
    if (err.detail && err.detail !== err.error) {
      return `${err.error}：${err.detail}`;
    }
    return err.error || err.rawBody || `HTTP ${err.status}`;
  }
  return err instanceof Error ? err.message : String(err);
}

function uniqueSortedStrings(list: string[]): string[] {
  return Array.from(new Set(list)).sort((a, b) => a.localeCompare(b));
}

function uniqueSortedNumbers(list: number[]): number[] {
  return Array.from(new Set(list)).sort((a, b) => a - b);
}

export const LogicalLibraryFormDrawer: React.FC<LogicalLibraryFormDrawerProps> = ({
  open,
  mode,
  librarySerial,
  namespace,
  editingRecord,
  unallocatedResources,
  onClose,
  onSuccess,
}) => {
  const [form] = Form.useForm<FormValues>();
  const { submitManagedMutation } = useTaskTracker();

  const [fixedUuid, setFixedUuid] = useState<string>('');
  const [submitting, setSubmitting] = useState(false);
  const [submitError, setSubmitError] = useState<string | null>(null);

  useEffect(() => {
    if (!open) {
      setSubmitError(null);
      setSubmitting(false);
      return;
    }

    setSubmitError(null);
    setFixedUuid(generateOperationUuid());

    if (mode === 'edit' && editingRecord) {
      form.setFieldsValue({
        name: editingRecord.name,
        drives: [...editingRecord.resources.drives],
        storage_slots: [...editingRecord.resources.storage_slots],
        ie_slots: [...editingRecord.resources.ie_slots],
      });
    } else {
      form.setFieldsValue({
        name: '',
        drives: [],
        storage_slots: [],
        ie_slots: [],
      });
    }
  }, [open, mode, editingRecord, form]);

  const driveOptions = useMemo(() => {
    const owned = mode === 'edit' && editingRecord ? editingRecord.resources.drives : [];
    const free = unallocatedResources?.drives ?? [];
    return uniqueSortedStrings([...owned, ...free]).map((serial) => ({
      label: serial,
      value: serial,
    }));
  }, [mode, editingRecord, unallocatedResources]);

  const storageSlotOptions = useMemo(() => {
    const owned = mode === 'edit' && editingRecord ? editingRecord.resources.storage_slots : [];
    const free = unallocatedResources?.storage_slots ?? [];
    return uniqueSortedNumbers([...owned, ...free]).map((slot) => ({
      label: String(slot),
      value: slot,
    }));
  }, [mode, editingRecord, unallocatedResources]);

  const ieSlotOptions = useMemo(() => {
    const owned = mode === 'edit' && editingRecord ? editingRecord.resources.ie_slots : [];
    const free = unallocatedResources?.ie_slots ?? [];
    return uniqueSortedNumbers([...owned, ...free]).map((slot) => ({
      label: String(slot),
      value: slot,
    }));
  }, [mode, editingRecord, unallocatedResources]);

  const handleFinish = async (values: FormValues) => {
    const drives = values.drives ?? [];
    const storageSlots = (values.storage_slots ?? []).map(Number);
    const ieSlots = (values.ie_slots ?? []).map(Number);

    const total = drives.length + storageSlots.length + ieSlots.length;
    if (total === 0) {
      setSubmitError('请至少选择 1 个物理驱动器、存储槽或 I/E 槽资源');
      return;
    }
    const storageSet = new Set(storageSlots);
    const overlap = ieSlots.filter((s) => storageSet.has(s));
    if (overlap.length > 0) {
      setSubmitError(`存储槽与 I/E 槽地址不能重叠：${overlap.join(', ')}`);
      return;
    }

    setSubmitting(true);
    setSubmitError(null);

    try {
      if (mode === 'create') {
        const action = buildCreateLogicalLibraryAction(librarySerial, namespace, {
          id: fixedUuid,
          name: values.name,
          resources: {
            drives,
            storage_slots: storageSlots,
            ie_slots: ieSlots,
          },
        });
        const outcome = await submitManagedMutation<CreateLogicalLibraryResponse>(action);
        if (outcome.outcome === 'confirmed') {
          message.success(`逻辑带库「${values.name}」已创建`);
          onSuccess({ operation: fixedUuid, logicalLibraryId: outcome.data.logical_library.id });
          onClose();
        } else {
          onClose();
        }
      } else if (editingRecord) {
        const action = buildReplaceLogicalLibraryAction(
          librarySerial,
          namespace,
          editingRecord.id,
          {
            revision: editingRecord.revision,
            operation: fixedUuid,
            replacement: {
              name: values.name,
              resources: {
                drives,
                storage_slots: storageSlots,
                ie_slots: ieSlots,
              },
            },
          },
        );
        const outcome = await submitManagedMutation<LogicalLibraryChangeReceipt>(action);
        if (outcome.outcome === 'confirmed') {
          message.success(`逻辑带库「${values.name}」已更新至修订号 ${outcome.data.logical_library.revision}`);
          onSuccess({ operation: fixedUuid, logicalLibraryId: editingRecord.id });
          onClose();
        } else {
          onClose();
        }
      }
    } catch (err) {
      setSubmitError(formatApiError(err));
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <Drawer
      title={mode === 'create' ? '新建逻辑带库' : '编辑逻辑带库'}
      width={560}
      open={open}
      onClose={onClose}
      destroyOnHidden
      maskClosable={!submitting}
      footer={
        <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8 }}>
          <Button onClick={onClose} disabled={submitting}>
            取消
          </Button>
          <Button
            type="primary"
            loading={submitting}
            onClick={() => form.submit()}
          >
            {mode === 'create' ? '提交创建' : '保存变更'}
          </Button>
        </div>
      }
    >
      <Space direction="vertical" size={16} style={{ width: '100%' }}>
        {submitError && (
          <Alert
            type="error"
            showIcon
            message={mode === 'create' ? '创建逻辑带库失败' : '更新逻辑带库失败'}
            description={submitError}
          />
        )}

        <Descriptions bordered size="small" column={1}>
          <Descriptions.Item label="物理带库">
            <MonoText>{librarySerial}</MonoText>
          </Descriptions.Item>
          {mode === 'create' ? (
            <Descriptions.Item label="固定幂等 UUID">
              <MonoText copyable>{fixedUuid}</MonoText>
            </Descriptions.Item>
          ) : (
            <>
              <Descriptions.Item label="逻辑带库 ID">
                <MonoText copyable>{editingRecord?.id}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="当前修订号 (revision)">
                <MonoText>{editingRecord ? String(editingRecord.revision) : '-'}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="变更操作 UUID">
                <MonoText copyable>{fixedUuid}</MonoText>
              </Descriptions.Item>
            </>
          )}
        </Descriptions>

        {!unallocatedResources && (
          <Alert
            type="warning"
            showIcon
            message="当前物理带库无可用库存观测"
            description="未分配资源列表暂不可用；提交创建或变更可能因库存不可用被拒绝（412 inventory_unavailable）。"
          />
        )}

        <Form<FormValues>
          form={form}
          layout="vertical"
          onFinish={(vals) => {
            void handleFinish(vals);
          }}
        >
          <Form.Item
            label="逻辑带库名称"
            name="name"
            rules={[
              { required: true, message: '请输入逻辑带库名称' },
              {
                validator: (_, value?: string) => {
                  if (!value) {
                    return Promise.resolve();
                  }
                  if (value !== value.trim()) {
                    return Promise.reject(new Error('名称首尾不能包含空白字符'));
                  }
                  if (value.includes('/')) {
                    return Promise.reject(new Error('名称不能包含斜杠 /'));
                  }
                  if (value === '.' || value === '..') {
                    return Promise.reject(new Error('名称不能为 . 或 ..'));
                  }
                  return Promise.resolve();
                },
              },
            ]}
          >
            <Input placeholder="例如：ll-prod" maxLength={255} disabled={submitting} />
          </Form.Item>

          <Form.Item label="物理驱动器" name="drives">
            <Select
              mode="multiple"
              allowClear
              placeholder="选择分配给该逻辑带库的驱动器序列号"
              options={driveOptions}
              disabled={submitting}
            />
          </Form.Item>

          <Form.Item label="存储槽地址" name="storage_slots">
            <Select
              mode="multiple"
              allowClear
              placeholder="选择分配给该逻辑带库的存储槽地址"
              options={storageSlotOptions}
              disabled={submitting}
            />
          </Form.Item>

          <Form.Item label="I/E 槽地址" name="ie_slots">
            <Select
              mode="multiple"
              allowClear
              placeholder="选择分配给该逻辑带库的 I/E 槽地址"
              options={ieSlotOptions}
              disabled={submitting}
            />
          </Form.Item>

          <Typography.Text type="secondary" style={{ fontSize: 12 }}>
            说明：若提交过程中发生网络中断或超时，系统将自动保留当前固定 UUID 作为待核对意图，不会静默更换新 UUID。
          </Typography.Text>
        </Form>
      </Space>
    </Drawer>
  );
};
