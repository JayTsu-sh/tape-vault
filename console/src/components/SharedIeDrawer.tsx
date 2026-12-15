import React, { useEffect, useRef, useState } from 'react';
import {
  Alert,
  Button,
  Drawer,
  Empty,
  List,
  Space,
  Spin,
  Tag,
  Typography,
} from 'antd';
import {
  ArrowLeftOutlined,
  CheckCircleOutlined,
  CloseCircleOutlined,
  InboxOutlined,
  QuestionCircleOutlined,
  ReloadOutlined,
  ToolOutlined,
} from '@ant-design/icons';
import { useLibraryContext } from '@/context/LibraryContext';
import { getLibraryDetail } from '@/services/librariesApi';
import { formatUserFacingError } from '@/services/http';
import type { SharedIeSlotItem, SlotItemStatus } from '@/services/types';
import { MonoText } from './MonoText';
import { StatusPill } from './StatusPill';
import type { StatusPillTone } from './StatusPill';

const SLOT_STATUS_META: Record<
  SlotItemStatus,
  { label: string; tone: StatusPillTone; icon: React.ReactNode }
> = {
  empty: { label: '空闲', tone: 'ok', icon: <CheckCircleOutlined /> },
  data: { label: '数据带', tone: 'warning', icon: <InboxOutlined /> },
  cleaning: { label: '清洗带', tone: 'neutral', icon: <ToolOutlined /> },
  reserved: { label: '已预留', tone: 'warning', icon: <CloseCircleOutlined /> },
  unknown: { label: '未知', tone: 'neutral', icon: <QuestionCircleOutlined /> },
};

function normalizeSharedIeSlots(raw: unknown): SharedIeSlotItem[] | null {
  if (!Array.isArray(raw)) {
    return null;
  }
  return raw.map((entry, idx) => {
    const obj = (entry && typeof entry === 'object' ? entry : {}) as Record<string, unknown>;
    const address = typeof obj.address === 'number' ? obj.address : idx + 1;
    const displayIndex =
      typeof obj.display_index === 'number' ? obj.display_index : idx + 1;
    const rawStatus = typeof obj.status === 'string' ? obj.status : '';
    const barcode = typeof obj.barcode === 'string' && obj.barcode ? obj.barcode : null;
    let status: SlotItemStatus = 'unknown';
    if (
      rawStatus === 'empty' ||
      rawStatus === 'data' ||
      rawStatus === 'cleaning' ||
      rawStatus === 'reserved' ||
      rawStatus === 'unknown'
    ) {
      status = rawStatus;
    } else if (barcode) {
      status = 'data';
    }
    return {
      address,
      display_index: displayIndex,
      status,
      barcode,
      pool_id: typeof obj.pool_id === 'string' ? obj.pool_id : null,
      pool_name: typeof obj.pool_name === 'string' ? obj.pool_name : null,
      logical_library_id:
        typeof obj.logical_library_id === 'string' ? obj.logical_library_id : null,
      logical_library_name:
        typeof obj.logical_library_name === 'string' ? obj.logical_library_name : null,
    };
  });
}

function extractSharedIeSlotsFromDetail(detail: Record<string, unknown>): SharedIeSlotItem[] | null {
  if (Array.isArray(detail.shared_ie_slots)) {
    return normalizeSharedIeSlots(detail.shared_ie_slots);
  }
  const inventory = detail.inventory as Record<string, unknown> | null | undefined;
  const slotLayout = inventory?.slot_layout as Record<string, unknown> | null | undefined;
  if (slotLayout) {
    if (Array.isArray(slotLayout.shared_ie_slots)) {
      return normalizeSharedIeSlots(slotLayout.shared_ie_slots);
    }
    if (Array.isArray(slotLayout.ie_slots)) {
      return normalizeSharedIeSlots(slotLayout.ie_slots);
    }
  }
  return null;
}

export const SharedIeDrawer: React.FC = () => {
  const {
    libraries,
    sharedIeDrawer,
    closeSharedIeDrawer,
    getContextForLibrary,
    contextsByLibrary,
    navigateWithScope,
  } = useLibraryContext();

  const [slots, setSlots] = useState<SharedIeSlotItem[] | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const reqSeqRef = useRef(0);
  const abortRef = useRef<AbortController | null>(null);

  const serial = sharedIeDrawer.librarySerial;
  const librarySummary = libraries.find((lib) => lib.library_serial === serial) ?? null;
  const displayName =
    librarySummary?.name && librarySummary.name !== librarySummary.library_serial
      ? `${librarySummary.name} (${librarySummary.library_serial})`
      : serial ?? '';

  const loadSlots = async (targetSerial: string) => {
    abortRef.current?.abort();
    const controller = new AbortController();
    abortRef.current = controller;
    const seq = reqSeqRef.current + 1;
    reqSeqRef.current = seq;

    // Prefer already-loaded shared_ie_slots from LibrarySummary if present
    const summaryMatch = libraries.find((lib) => lib.library_serial === targetSerial);
    if (summaryMatch?.shared_ie_slots) {
      setSlots(summaryMatch.shared_ie_slots);
      setError(null);
      setLoading(false);
      return;
    }

    setLoading(true);
    setError(null);
    try {
      let namespace: string | undefined = contextsByLibrary[targetSerial]?.namespace;
      if (!namespace) {
        const ctx = await getContextForLibrary(targetSerial);
        if (reqSeqRef.current !== seq) {
          return;
        }
        namespace = ctx?.namespace;
      }
      if (!namespace) {
        setSlots(null);
        setLoading(false);
        return;
      }
      const res = await getLibraryDetail(targetSerial, namespace, controller.signal);
      if (reqSeqRef.current !== seq) {
        return;
      }
      const extracted = extractSharedIeSlotsFromDetail(
        res.library as unknown as Record<string, unknown>,
      );
      setSlots(extracted);
    } catch (err) {
      if (reqSeqRef.current !== seq) {
        return;
      }
      if (err instanceof Error && err.name === 'AbortError') {
        return;
      }
      setError(formatUserFacingError(err));
      setSlots(null);
    } finally {
      if (reqSeqRef.current === seq) {
        setLoading(false);
      }
    }
  };

  useEffect(() => {
    if (sharedIeDrawer.open && serial) {
      void loadSlots(serial);
    } else {
      abortRef.current?.abort();
    }
    return () => {
      abortRef.current?.abort();
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [sharedIeDrawer.open, serial]);

  const totalCount = slots ? slots.length : null;
  const occupiedCount = slots
    ? slots.filter((s) => s.status === 'data' || s.status === 'cleaning' || s.status === 'reserved')
        .length
    : null;

  const returnLabel = sharedIeDrawer.returnContext?.label
    ? `返回${sharedIeDrawer.returnContext.label}`
    : '关闭';

  return (
    <Drawer
      title={`共享 I/E 槽位 · ${displayName || '物理带库'}`}
      placement="right"
      width={520}
      open={sharedIeDrawer.open}
      onClose={closeSharedIeDrawer}
      extra={
        <Space>
          {serial && (
            <Button
              size="small"
              icon={<ReloadOutlined />}
              loading={loading}
              onClick={() => void loadSlots(serial)}
            >
              刷新
            </Button>
          )}
          <Button
            size="small"
            type="primary"
            icon={sharedIeDrawer.returnContext?.label ? <ArrowLeftOutlined /> : undefined}
            onClick={closeSharedIeDrawer}
          >
            {returnLabel}
          </Button>
        </Space>
      }
    >
      <Space direction="vertical" size={14} style={{ width: '100%' }}>
        <Alert
          type="info"
          showIcon
          message={`由 ${displayName || '当前物理带库'} 内所有逻辑带库共用`}
          description="共享进出口归物理带库统一管理，无需分配、回收或设置逻辑带库配额。关闭此侧栏不会丢失原页面的表单输入或当前选择。"
        />

        <div
          style={{
            display: 'flex',
            justifyContent: 'space-between',
            alignItems: 'center',
            padding: '8px 12px',
            background: '#fafafa',
            border: '1px solid #f0f0f0',
            borderRadius: 6,
          }}
        >
          <Typography.Text strong>共享 I/E 占用</Typography.Text>
          <Typography.Text strong>
            {totalCount !== null && occupiedCount !== null
              ? `已占用 ${occupiedCount} / 共 ${totalCount}`
              : '—'}
          </Typography.Text>
        </div>

        {error && (
          <Alert
            type="error"
            showIcon
            message="无法加载共享进出口库存"
            description={error}
          />
        )}

        {loading ? (
          <div style={{ textAlign: 'center', padding: '40px 0' }}>
            <Spin tip="正在读取共享 I/E 槽位..." />
          </div>
        ) : slots === null ? (
          <Empty
            image={Empty.PRESENTED_IMAGE_SIMPLE}
            description="暂无共享进出口库存信息"
          />
        ) : slots.length === 0 ? (
          <Empty
            image={Empty.PRESENTED_IMAGE_SIMPLE}
            description="当前物理带库无共享 I/E 槽位"
          />
        ) : (
          <List
            bordered
            dataSource={slots}
            renderItem={(slot, idx) => {
              const meta = SLOT_STATUS_META[slot.status] ?? SLOT_STATUS_META.unknown;
              const numLabel = String(slot.display_index ?? idx + 1).padStart(2, '0');
              return (
                <List.Item
                  actions={
                    slot.barcode && serial
                      ? [
                          <Button
                            key="view-tape"
                            type="link"
                            size="small"
                            onClick={() => {
                              closeSharedIeDrawer();
                              navigateWithScope('/tapes', { librarySerial: serial });
                            }}
                          >
                            查看磁带
                          </Button>,
                        ]
                      : undefined
                  }
                >
                  <Space direction="vertical" size={4} style={{ width: '100%' }}>
                    <Space size={8} wrap>
                      <Typography.Text strong>I/E {numLabel}</Typography.Text>
                      <StatusPill tone={meta.tone}>
                        {meta.icon}
                        <span>{meta.label}</span>
                      </StatusPill>
                      {slot.barcode && <MonoText copyable>{slot.barcode}</MonoText>}
                    </Space>
                    <Space size={12} wrap style={{ fontSize: 12, color: '#8c8c8c' }}>
                      <span>
                        元素地址：<MonoText>{slot.address}</MonoText>
                      </span>
                      {slot.pool_name && <Tag style={{ marginInlineEnd: 0 }}>池：{slot.pool_name}</Tag>}
                      {slot.logical_library_name && (
                        <Tag style={{ marginInlineEnd: 0 }}>
                          逻辑库：{slot.logical_library_name}
                        </Tag>
                      )}
                    </Space>
                  </Space>
                </List.Item>
              );
            }}
          />
        )}
      </Space>
    </Drawer>
  );
};
