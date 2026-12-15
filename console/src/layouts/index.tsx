import React, { useState } from 'react';
import { Alert, ConfigProvider, Layout, Menu, Select, Space, Tooltip } from 'antd';
import type { MenuProps } from 'antd';
import zhCN from 'antd/locale/zh_CN';
import {
  AppstoreOutlined,
  ClusterOutlined,
  DashboardOutlined,
  DatabaseOutlined,
  HddOutlined,
  MenuFoldOutlined,
  MenuUnfoldOutlined,
  PartitionOutlined,
  UnorderedListOutlined,
} from '@ant-design/icons';
import { Outlet, useLocation, useNavigate } from 'umi';
import { LibraryProvider, useLibraryContext } from '@/context/LibraryContext';
import { MonoText } from '@/components/MonoText';
import { StatusPill } from '@/components/StatusPill';
import styles from './index.less';

const { Header, Sider, Content } = Layout;

const NAV_ITEMS: MenuProps['items'] = [
  { key: '/resources', icon: <DashboardOutlined />, label: '资源总览' },
  { key: '/libraries', icon: <ClusterOutlined />, label: '物理带库' },
  { key: '/logical-libraries', icon: <PartitionOutlined />, label: '逻辑带库' },
  { key: '/drives', icon: <HddOutlined />, label: '驱动器与节点' },
  { key: '/pools', icon: <DatabaseOutlined />, label: '存储池' },
  { key: '/tapes', icon: <AppstoreOutlined />, label: '磁带管理' },
  { key: '/tasks', icon: <UnorderedListOutlined />, label: '管理任务' },
];

const ShellInner: React.FC = () => {
  const [collapsed, setCollapsed] = useState(false);
  const location = useLocation();
  const navigate = useNavigate();
  const {
    libraries,
    selectedLibrary,
    epoch,
    ready,
    isReadOnly,
    banner,
    loading,
    contextLoading,
    selectLibrary,
    dismissBanner,
  } = useLibraryContext();

  const activeKey =
    NAV_ITEMS?.find((item) => item && typeof item.key === 'string' && location.pathname.startsWith(item.key))
      ?.key?.toString() ?? '/resources';

  return (
    <Layout className={styles['tv-shell']}>
      <Header className={styles['tv-header']}>
        <div className={styles['tv-header-brand']}>
          <span className={styles['tv-header-title']}>Tape Vault 磁带库管理控制台</span>
        </div>

        <div className={styles['tv-header-controls']}>
          <span className={styles['tv-header-label']}>物理带库:</span>
          <Select
            aria-label="选择物理带库"
            style={{ minWidth: 180 }}
            size="middle"
            loading={loading}
            value={selectedLibrary ?? undefined}
            placeholder="暂无物理带库"
            onChange={(value) => selectLibrary(value)}
            options={libraries.map((lib) => ({
              value: lib.library_serial,
              label: (
                <Space size={6}>
                  <MonoText>{lib.library_serial}</MonoText>
                </Space>
              ),
            }))}
          />
          {epoch !== null && (
            <Tooltip title="当前物理带库接受的管理代次">
              <span className={styles['tv-header-label']}>
                代次 <MonoText>{contextLoading ? '...' : epoch}</MonoText>
              </span>
            </Tooltip>
          )}
          {ready ? (
            <StatusPill tone={isReadOnly ? 'warning' : 'ok'}>
              {isReadOnly ? '只读' : '就绪'}
            </StatusPill>
          ) : (
            <StatusPill tone="error">降级</StatusPill>
          )}
        </div>
      </Header>

      <Layout>
        <Sider
          theme="light"
          width={215}
          collapsedWidth={64}
          collapsible
          collapsed={collapsed}
          trigger={null}
          className={styles['tv-sider']}
        >
          <div style={{ display: 'flex', flexDirection: 'column', height: '100%' }}>
            <Menu
              mode="inline"
              selectedKeys={[activeKey]}
              items={NAV_ITEMS}
              className={styles['tv-sider-menu']}
              style={{ flex: 1 }}
              onClick={({ key }) => navigate(key)}
            />
            <div
              role="button"
              tabIndex={0}
              aria-label={collapsed ? '展开侧边栏' : '折叠侧边栏'}
              className={styles['tv-sider-trigger']}
              onClick={() => setCollapsed((prev) => !prev)}
              onKeyDown={(e) => {
                if (e.key === 'Enter' || e.key === ' ') {
                  setCollapsed((prev) => !prev);
                }
              }}
            >
              {collapsed ? <MenuUnfoldOutlined /> : <MenuFoldOutlined />}
            </div>
          </div>
        </Sider>

        <Content className={styles['tv-content']}>
          {banner && (
            <Alert
              className={styles['tv-global-banner']}
              type={banner.severity}
              showIcon
              closable={banner.type !== 'degraded'}
              onClose={dismissBanner}
              message={banner.message}
              description={<MonoText>{banner.detail}</MonoText>}
            />
          )}
          <Outlet />
        </Content>
      </Layout>
    </Layout>
  );
};

const ConsoleLayout: React.FC = () => {
  return (
    <ConfigProvider
      locale={zhCN}
      theme={{
        token: {
          colorPrimary: '#2a68bf',
          borderRadius: 6,
          colorBgLayout: '#f0f2f5',
        },
      }}
    >
      <LibraryProvider>
        <ShellInner />
      </LibraryProvider>
    </ConfigProvider>
  );
};

export default ConsoleLayout;
