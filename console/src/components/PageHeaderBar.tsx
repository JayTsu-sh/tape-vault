import React from 'react';
import { Breadcrumb, Button, Space, Tag, Tooltip, Typography } from 'antd';
import { ReloadOutlined, ClockCircleOutlined, DatabaseOutlined } from '@ant-design/icons';
import { ALL_LIBRARIES, useLibraryContext } from '@/context/LibraryContext';
import type { InventoryState } from '@/services/types';

export interface BreadcrumbItem {
  title: string;
  path?: string;
  onClick?: () => void;
}

export interface PageHeaderBarProps {
  title: string;
  breadcrumbs?: BreadcrumbItem[];
  subtitle?: React.ReactNode;
  /** Override scope tag label; defaults to global physical library scope. */
  scopeLabel?: string;
  /** Additional scope tags such as logical library or pool name. */
  extraScopeTags?: string[];
  /** Timestamp of the latest inventory collection (库存采集时间). */
  inventoryCollectedAt?: string | null;
  /** Inventory freshness state for display hint. */
  inventoryState?: InventoryState | null;
  /** Override page refresh timestamp (页面刷新时间); defaults to context pageRefreshedAt. */
  pageRefreshedAt?: string | null;
  /** Primary CTA button on the right (at most one prominent button per Section 2.1). */
  primaryAction?: React.ReactNode;
  /** Secondary actions rendered beside the refresh button. */
  extra?: React.ReactNode;
  /** Refresh handler (re-queries saved data only, never triggers device rescan). */
  onRefresh?: () => void;
  refreshing?: boolean;
  hideRefresh?: boolean;
}

export function formatDisplayTime(iso?: string | null): string {
  if (!iso) {
    return '—';
  }
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) {
    return iso;
  }
  const pad = (n: number) => String(n).padStart(2, '0');
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`;
}

export const PageHeaderBar: React.FC<PageHeaderBarProps> = ({
  title,
  breadcrumbs,
  subtitle,
  scopeLabel,
  extraScopeTags,
  inventoryCollectedAt,
  inventoryState,
  pageRefreshedAt: pageRefreshedAtProp,
  primaryAction,
  extra,
  onRefresh,
  refreshing = false,
  hideRefresh = false,
}) => {
  const {
    selectedLibrary,
    activeLibrary,
    pageRefreshedAt: ctxRefreshedAt,
    navigateWithScope,
    refreshAll,
  } = useLibraryContext();

  const resolvedScopeLabel =
    scopeLabel ??
    (!selectedLibrary || selectedLibrary === ALL_LIBRARIES
      ? '全部物理带库'
      : activeLibrary?.name && activeLibrary.name !== activeLibrary.library_serial
        ? `${activeLibrary.name} (${activeLibrary.library_serial})`
        : selectedLibrary);

  const resolvedPageRefreshedAt =
    pageRefreshedAtProp !== undefined ? pageRefreshedAtProp : ctxRefreshedAt;

  const inventoryTimeText =
    inventoryState === 'uncollected'
      ? '未采集'
      : inventoryCollectedAt
        ? formatDisplayTime(inventoryCollectedAt)
        : '—';

  const handleRefresh = () => {
    if (onRefresh) {
      onRefresh();
    } else {
      void refreshAll();
    }
  };

  return (
    <div
      className="tv-page-card"
      style={{
        marginBottom: 16,
        display: 'flex',
        flexDirection: 'column',
        gap: 10,
      }}
    >
      {breadcrumbs && breadcrumbs.length > 0 && (
        <Breadcrumb
          items={breadcrumbs.map((item) => ({
            title:
              item.path || item.onClick ? (
                <a
                  onClick={(e) => {
                    e.preventDefault();
                    if (item.onClick) {
                      item.onClick();
                    } else if (item.path) {
                      navigateWithScope(item.path);
                    }
                  }}
                >
                  {item.title}
                </a>
              ) : (
                item.title
              ),
          }))}
        />
      )}

      <div
        style={{
          display: 'flex',
          alignItems: 'flex-start',
          justifyContent: 'space-between',
          flexWrap: 'wrap',
          gap: 12,
        }}
      >
        <div style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
          <Space size={10} align="center" wrap>
            <Typography.Title level={4} style={{ margin: 0 }}>
              {title}
            </Typography.Title>
            <Tag color="geekblue" style={{ marginInlineEnd: 0 }}>
              范围：{resolvedScopeLabel}
            </Tag>
            {extraScopeTags?.map((tag) => (
              <Tag key={tag} style={{ marginInlineEnd: 0 }}>
                {tag}
              </Tag>
            ))}
          </Space>

          {subtitle && (
            <Typography.Text type="secondary" style={{ fontSize: 13 }}>
              {subtitle}
            </Typography.Text>
          )}

          <Space size={16} wrap style={{ fontSize: 12, color: '#4e5969' }}>
            <span>
              <DatabaseOutlined style={{ marginRight: 4 }} />
              库存采集时间：{inventoryTimeText}
              {inventoryState === 'stale' && (
                <Tag color="warning" style={{ marginLeft: 6, marginInlineEnd: 0 }}>
                  库存已过期
                </Tag>
              )}
              {inventoryState === 'uncollected' && (
                <Tag color="default" style={{ marginLeft: 6, marginInlineEnd: 0 }}>
                  未采集
                </Tag>
              )}
            </span>
            <span>
              <ClockCircleOutlined style={{ marginRight: 4 }} />
              页面刷新时间：{formatDisplayTime(resolvedPageRefreshedAt)}
            </span>
          </Space>
        </div>

        <Space size={8} wrap>
          {extra}
          {!hideRefresh && (
            <Tooltip title="重新查询已保存的数据，不会触发设备重新盘点">
              <Button icon={<ReloadOutlined />} loading={refreshing} onClick={handleRefresh}>
                刷新
              </Button>
            </Tooltip>
          )}
          {primaryAction}
        </Space>
      </div>
    </div>
  );
};
