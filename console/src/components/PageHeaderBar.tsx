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
    <div className="tv-page-card tv-page-header">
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

      <div className="tv-page-header__row">
        <div className="tv-page-header__left">
          <Space size={10} align="center" wrap>
            <Typography.Title level={4} className="tv-page-header__title">
              {title}
            </Typography.Title>
            <Tag className="tv-page-header__scope-tag">范围：{resolvedScopeLabel}</Tag>
            {extraScopeTags?.map((tag) => (
              <Tag key={tag} style={{ marginInlineEnd: 0, borderRadius: 999 }}>
                {tag}
              </Tag>
            ))}
          </Space>

          {subtitle && (
            <Typography.Text type="secondary" style={{ fontSize: 13 }}>
              {subtitle}
            </Typography.Text>
          )}

          <div className="tv-page-header__meta">
            <span className="tv-page-header__meta-item">
              <DatabaseOutlined />
              <span>库存采集时间：{inventoryTimeText}</span>
              {inventoryState === 'stale' && (
                <Tag color="warning" style={{ marginLeft: 4, marginInlineEnd: 0 }}>
                  库存已过期
                </Tag>
              )}
              {inventoryState === 'uncollected' && (
                <Tag color="default" style={{ marginLeft: 4, marginInlineEnd: 0 }}>
                  未采集
                </Tag>
              )}
            </span>
            <span className="tv-page-header__meta-item">
              <ClockCircleOutlined />
              <span>页面刷新时间：{formatDisplayTime(resolvedPageRefreshedAt)}</span>
            </span>
          </div>
        </div>

        <div className="tv-page-header__actions">
          {extra}
          {!hideRefresh && (
            <Tooltip title="重新查询已保存的数据，不会触发设备重新盘点">
              <Button icon={<ReloadOutlined />} loading={refreshing} onClick={handleRefresh}>
                刷新
              </Button>
            </Tooltip>
          )}
          {primaryAction}
        </div>
      </div>
    </div>
  );
};
