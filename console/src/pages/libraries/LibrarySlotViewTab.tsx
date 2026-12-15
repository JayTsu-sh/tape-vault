import React, { useMemo, useState } from 'react';
import { Alert, Button, Card, Empty, List, Select, Space, Tag, Typography } from 'antd';
import {
  CheckCircleOutlined,
  CloseCircleOutlined,
  HddOutlined,
  InboxOutlined,
  QuestionCircleOutlined,
  ToolOutlined,
} from '@ant-design/icons';
import { MonoText } from '@/components/MonoText';
import { StatusPill } from '@/components/StatusPill';
import type { StatusPillTone } from '@/components/StatusPill';
import type { DriveItem } from '@/services/drivesApi';
import type { LogicalLibraryRecord } from '@/services/logicalLibrariesApi';
import type {
  InventoryState,
  RobotMediaItem,
  SharedIeSlotItem,
  SlotItemStatus,
  StorageSlotItem,
} from '@/services/types';

const ALL_LOGICAL = '__ALL__';

const STORAGE_SLOT_META: Record<
  SlotItemStatus,
  { label: string; tone: StatusPillTone; icon: React.ReactNode }
> = {
  empty: { label: '空闲', tone: 'ok', icon: <CheckCircleOutlined /> },
  data: { label: '数据带', tone: 'warning', icon: <InboxOutlined /> },
  cleaning: { label: '清洗带', tone: 'neutral', icon: <ToolOutlined /> },
  reserved: { label: '已预留', tone: 'warning', icon: <CloseCircleOutlined /> },
  unknown: { label: '未知', tone: 'neutral', icon: <QuestionCircleOutlined /> },
};

const SHARED_IE_META: Record<
  SlotItemStatus,
  { label: string; tone: StatusPillTone; icon: React.ReactNode }
> = {
  empty: { label: '空闲', tone: 'ok', icon: <CheckCircleOutlined /> },
  data: { label: '已占用 · 数据带', tone: 'warning', icon: <InboxOutlined /> },
  cleaning: { label: '已占用 · 清洗带', tone: 'neutral', icon: <ToolOutlined /> },
  reserved: { label: '已占用 · 已预留', tone: 'warning', icon: <CloseCircleOutlined /> },
  unknown: { label: '未知', tone: 'neutral', icon: <QuestionCircleOutlined /> },
};

export interface LibrarySlotViewTabProps {
  librarySerial: string;
  libraryDisplayName: string;
  inventoryState: InventoryState;
  drives: DriveItem[];
  storageSlots: StorageSlotItem[] | null;
  sharedIeSlots: SharedIeSlotItem[] | null;
  robotMedia: RobotMediaItem[];
  layoutComplete: boolean;
  logicalLibraries: LogicalLibraryRecord[];
  onOpenTape: (barcode: string) => void;
}

function resolveDriveBarcode(drive: DriveItem): string | null {
  const candidates = [drive.barcode, drive.loaded_barcode, drive.tape, drive.media];
  for (const c of candidates) {
    if (typeof c === 'string' && c.trim()) {
      return c.trim();
    }
  }
  return null;
}

function resolveDriveMountMeta(drive: DriveItem): { label: string; tone: StatusPillTone } {
  if (drive.mount_state === 'loaded') {
    return { label: '已装带', tone: 'warning' };
  }
  if (drive.mount_state === 'empty') {
    return { label: '空闲', tone: 'ok' };
  }
  if (drive.mount_state === 'unknown') {
    return { label: '未知', tone: 'neutral' };
  }
  if (resolveDriveBarcode(drive)) {
    return { label: '已装带', tone: 'warning' };
  }
  return { label: '未知', tone: 'neutral' };
}

export const LibrarySlotViewTab: React.FC<LibrarySlotViewTabProps> = ({
  libraryDisplayName,
  inventoryState,
  drives,
  storageSlots,
  sharedIeSlots,
  robotMedia,
  layoutComplete,
  logicalLibraries,
  onOpenTape,
}) => {
  const [selectedLogicalId, setSelectedLogicalId] = useState<string>(ALL_LOGICAL);

  const selectedLogicalLib = useMemo(
    () => logicalLibraries.find((ll) => ll.id === selectedLogicalId) ?? null,
    [logicalLibraries, selectedLogicalId],
  );

  const filteredDrives = useMemo(() => {
    if (!selectedLogicalLib) {
      return drives;
    }
    const driveSet = new Set(selectedLogicalLib.resources?.drives ?? []);
    return drives.filter(
      (drv) =>
        drv.logical_library_id === selectedLogicalLib.id ||
        driveSet.has(drv.serial),
    );
  }, [drives, selectedLogicalLib]);

  const filteredStorageSlots = useMemo(() => {
    if (!storageSlots) {
      return [];
    }
    if (!selectedLogicalLib) {
      return storageSlots;
    }
    const slotSet = new Set(selectedLogicalLib.resources?.storage_slots ?? []);
    return storageSlots.filter(
      (slot) =>
        slot.logical_library_id === selectedLogicalLib.id ||
        slotSet.has(slot.address),
    );
  }, [selectedLogicalLib, storageSlots]);

  const ieCollected = inventoryState !== 'uncollected' && sharedIeSlots !== null;
  const ieTotal = ieCollected && sharedIeSlots ? sharedIeSlots.length : null;
  const ieOccupied =
    ieCollected && sharedIeSlots
      ? sharedIeSlots.filter(
          (slot) =>
            slot.status === 'data' || slot.status === 'cleaning' || slot.status === 'reserved',
        ).length
      : null;

  return (
    <Space direction="vertical" size={16} style={{ width: '100%' }}>
      {/* Header & Logical Library Filter */}
      <div
        style={{
          display: 'flex',
          justifyContent: 'space-between',
          alignItems: 'center',
          flexWrap: 'wrap',
          gap: 8,
        }}
      >
        <Typography.Text strong>
          物理带库 / {libraryDisplayName} / 槽位视图
        </Typography.Text>
        <Space size={8}>
          <Typography.Text type="secondary">逻辑库筛选：</Typography.Text>
          <Select
            aria-label="槽位视图逻辑库筛选"
            size="small"
            style={{ minWidth: 160 }}
            value={selectedLogicalId}
            onChange={(val) => setSelectedLogicalId(val)}
            options={[
              { label: '全部', value: ALL_LOGICAL },
              ...logicalLibraries.map((ll) => ({
                label: ll.name,
                value: ll.id,
              })),
            ]}
          />
        </Space>
      </div>

      {/* Upper Section: Drives & Storage Slots (Logical Schematic) */}
      <Card
        size="small"
        data-testid="slot-view-upper-section"
        style={
          selectedLogicalLib
            ? { borderColor: '#1677ff', background: '#f5f9ff' }
            : undefined
        }
        title={
          <Space size={8} wrap>
            <span>
              {selectedLogicalLib
                ? `驱动器与存储槽位 · ${selectedLogicalLib.name}`
                : '驱动器与存储槽位'}
            </span>
            <Tag color="default">逻辑示意</Tag>
          </Space>
        }
      >
        <Space direction="vertical" size={12} style={{ width: '100%' }}>
          <Typography.Text type="secondary" style={{ fontSize: 12 }}>
            按地址顺序以逻辑示意展示驱动器与存储槽位，不代表真实机柜物理布局。点击有带位置可进入对应磁带详情。
          </Typography.Text>

          {inventoryState === 'uncollected' ? (
            <Alert
              type="info"
              showIcon
              message="库存未采集"
              description="当前物理带库尚未采集库存，无法展示驱动器与存储槽位状态。"
            />
          ) : (
            <>
              {/* Drives */}
              <div>
                <Typography.Text strong style={{ display: 'block', marginBottom: 8 }}>
                  驱动器（{filteredDrives.length}）
                </Typography.Text>
                {filteredDrives.length === 0 ? (
                  <Typography.Text type="secondary">当前范围内无驱动器记录</Typography.Text>
                ) : (
                  <Space wrap size={8}>
                    {filteredDrives.map((drv) => {
                      const mountMeta = resolveDriveMountMeta(drv);
                      const barcode = resolveDriveBarcode(drv);
                      return (
                        <div
                          key={drv.serial}
                          data-testid={`slot-view-drive-${drv.serial}`}
                          onClick={() => {
                            if (barcode) {
                              onOpenTape(barcode);
                            }
                          }}
                          style={{
                            border: '1px solid #d9d9d9',
                            borderRadius: 6,
                            padding: '8px 12px',
                            minWidth: 180,
                            background: '#ffffff',
                            cursor: barcode ? 'pointer' : 'default',
                          }}
                        >
                          <Space direction="vertical" size={4} style={{ width: '100%' }}>
                            <Space size={6}>
                              <HddOutlined />
                              <Typography.Text strong>驱动器 {drv.serial}</Typography.Text>
                            </Space>
                            <Space size={6} wrap>
                              <StatusPill tone={mountMeta.tone}>{mountMeta.label}</StatusPill>
                              {barcode && <MonoText>{barcode}</MonoText>}
                            </Space>
                            {typeof drv.address === 'number' && (
                              <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                                地址：{drv.address}
                              </Typography.Text>
                            )}
                          </Space>
                        </div>
                      );
                    })}
                  </Space>
                )}
              </div>

              {/* Storage Slots */}
              <div>
                <Typography.Text strong style={{ display: 'block', marginBottom: 8 }}>
                  存储槽位（已知 {filteredStorageSlots.length}）
                </Typography.Text>

                {!layoutComplete && (
                  <Alert
                    type="warning"
                    showIcon
                    style={{ marginBottom: 10 }}
                    message="暂无完整槽位布局"
                    description="当前缺失完整地址布局信息，以下仅列出已知槽位位置，不虚构空闲槽位。"
                  />
                )}

                {filteredStorageSlots.length === 0 ? (
                  <Typography.Text type="secondary">
                    {layoutComplete ? '当前范围内无存储槽位' : '暂无已知存储槽位明细'}
                  </Typography.Text>
                ) : (
                  <Space wrap size={8}>
                    {filteredStorageSlots.map((slot, idx) => {
                      const meta = STORAGE_SLOT_META[slot.status] ?? STORAGE_SLOT_META.unknown;
                      const slotLabel = String(slot.display_index ?? idx + 1).padStart(2, '0');
                      const clickable = Boolean(slot.barcode);
                      return (
                        <div
                          key={`${slot.address}-${idx}`}
                          data-testid={`storage-slot-${slot.address}`}
                          onClick={() => {
                            if (slot.barcode) {
                              onOpenTape(slot.barcode);
                            }
                          }}
                          style={{
                            border: '1px solid #d9d9d9',
                            borderRadius: 6,
                            padding: '8px 12px',
                            minWidth: 168,
                            background: '#ffffff',
                            cursor: clickable ? 'pointer' : 'default',
                          }}
                        >
                          <Space direction="vertical" size={4} style={{ width: '100%' }}>
                            <Space size={6} style={{ justifyContent: 'space-between', width: '100%' }}>
                              <Typography.Text strong>存储槽 {slotLabel}</Typography.Text>
                              <Typography.Text type="secondary" style={{ fontSize: 11 }}>
                                地址 {slot.address}
                              </Typography.Text>
                            </Space>
                            <Space size={6} wrap>
                              <StatusPill tone={meta.tone}>
                                {meta.icon}
                                <span>{meta.label}</span>
                              </StatusPill>
                              {slot.barcode && <MonoText>{slot.barcode}</MonoText>}
                            </Space>
                          </Space>
                        </div>
                      );
                    })}
                  </Space>
                )}
              </div>

              {/* Robot Media */}
              {robotMedia.length > 0 && (
                <div
                  data-testid="slot-view-robot-media"
                  style={{
                    border: '1px dashed #faad14',
                    borderRadius: 6,
                    padding: '10px 12px',
                    background: '#fffbe6',
                  }}
                >
                  <Typography.Text strong style={{ display: 'block', marginBottom: 6 }}>
                    机械手中介质（{robotMedia.length}）
                  </Typography.Text>
                  <Space wrap size={8}>
                    {robotMedia.map((item, idx) => (
                      <Tag
                        key={`${item.address ?? idx}-${item.barcode ?? 'unknown'}`}
                        color="gold"
                        style={{ cursor: item.barcode ? 'pointer' : 'default' }}
                        onClick={() => {
                          if (item.barcode) {
                            onOpenTape(item.barcode);
                          }
                        }}
                      >
                        机械手{item.address !== undefined ? ` #${item.address}` : ''}：
                        {item.barcode ? <MonoText>{item.barcode}</MonoText> : '未知介质'}
                      </Tag>
                    ))}
                  </Space>
                </div>
              )}
            </>
          )}
        </Space>
      </Card>

      {/* Lower Section: Shared I/E Slots (ALWAYS retained, NEVER carries logical library name or color — AC13) */}
      <Card
        size="small"
        data-testid="slot-view-shared-ie-section"
        style={{ borderColor: '#d9d9d9', background: '#fafafa' }}
        title={<span data-testid="shared-ie-section-title">共享 I/E 槽位</span>}
        extra={
          <Typography.Text strong data-testid="shared-ie-section-count">
            {ieTotal !== null && ieOccupied !== null
              ? `已占用 ${ieOccupied} / 共 ${ieTotal}`
              : '—'}
          </Typography.Text>
        }
      >
        <Space direction="vertical" size={10} style={{ width: '100%' }}>
          <Typography.Text type="secondary" style={{ fontSize: 12 }}>
            由 {libraryDisplayName} 内所有逻辑带库共用
          </Typography.Text>

          {!ieCollected || sharedIeSlots === null ? (
            <Empty
              image={Empty.PRESENTED_IMAGE_SIMPLE}
              description="暂无共享进出口库存信息"
            />
          ) : sharedIeSlots.length === 0 ? (
            <Empty
              image={Empty.PRESENTED_IMAGE_SIMPLE}
              description="当前物理带库无共享 I/E 槽位"
            />
          ) : (
            <List
              bordered
              size="small"
              style={{ background: '#ffffff' }}
              dataSource={sharedIeSlots}
              renderItem={(slot, idx) => {
                const meta = SHARED_IE_META[slot.status] ?? SHARED_IE_META.unknown;
                const ieLabel = String(slot.display_index ?? idx + 1).padStart(2, '0');
                return (
                  <List.Item
                    data-testid={`shared-ie-slot-${slot.address}`}
                    actions={
                      slot.barcode
                        ? [
                            <Button
                              key="view-tape"
                              type="link"
                              size="small"
                              onClick={() => onOpenTape(slot.barcode!)}
                            >
                              查看磁带
                            </Button>,
                          ]
                        : undefined
                    }
                  >
                    <Space size={10} wrap>
                      <Typography.Text strong>I/E {ieLabel}</Typography.Text>
                      <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                        地址 <MonoText>{slot.address}</MonoText>
                      </Typography.Text>
                      <StatusPill tone={meta.tone}>
                        {meta.icon}
                        <span>{meta.label}</span>
                      </StatusPill>
                      {slot.barcode && <MonoText copyable>{slot.barcode}</MonoText>}
                    </Space>
                  </List.Item>
                );
              }}
            />
          )}
        </Space>
      </Card>
    </Space>
  );
};
