import React, { useState } from 'react';
import {
  Alert,
  Badge,
  Button,
  ConfigProvider,
  Drawer,
  Empty,
  Layout,
  List,
  Menu,
  Select,
  Space,
  Tooltip,
  Typography,
} from 'antd';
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
  SyncOutlined,
  UnorderedListOutlined,
} from '@ant-design/icons';
import { Outlet, useLocation, useNavigate } from 'umi';
import { LibraryProvider, useLibraryContext } from '@/context/LibraryContext';
import { TaskTrackerProvider, useTaskTracker } from '@/context/TaskTrackerContext';
import { MonoText } from '@/components/MonoText';
import { StatusPill } from '@/components/StatusPill';
import type { StatusPillTone } from '@/components/StatusPill';
import type { ManagementTaskStatus } from '@/services/tasksApi';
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

const TASK_STATUS_META: Record<ManagementTaskStatus, { label: string; tone: StatusPillTone }> = {
  queued: { label: '排队中', tone: 'neutral' },
  running: { label: '运行中', tone: 'warning' },
  succeeded: { label: '已成功', tone: 'ok' },
  failed: { label: '已失败', tone: 'error' },
  cancelled: { label: '已取消', tone: 'neutral' },
};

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
  const {
    trackedTasks,
    activeCount,
    pendingCount,
    drawerOpen,
    openDrawer,
    closeDrawer,
    clearCompletedTasks,
  } = useTaskTracker();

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
          <Badge count={activeCount} size="small" offset={[-2, 2]}>
            <Button
              size="middle"
              className={styles['tv-header-task-btn']}
              icon={<SyncOutlined spin={activeCount > 0} />}
              onClick={openDrawer}
            >
              运行中任务
            </Button>
          </Badge>
          {pendingCount > 0 && (
            <Tooltip title="存在结果未知的待核对意图，请前往管理任务页核对">
              <Button
                size="small"
                danger
                type="primary"
                onClick={() => navigate('/tasks')}
              >
                待核对 {pendingCount}
              </Button>
            </Tooltip>
          )}
          {ready === null ? (
            <StatusPill tone="neutral">检测中</StatusPill>
          ) : ready ? (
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

      <Drawer
        title="活跃管理任务"
        placement="right"
        width={460}
        open={drawerOpen}
        onClose={closeDrawer}
        extra={
          <Space>
            {trackedTasks.some((t) => t.status !== 'queued' && t.status !== 'running') && (
              <Button size="small" onClick={clearCompletedTasks}>
                清理已结束
              </Button>
            )}
            <Button
              size="small"
              type="primary"
              onClick={() => {
                closeDrawer();
                navigate('/tasks');
              }}
            >
              全部管理任务
            </Button>
          </Space>
        }
      >
        {trackedTasks.length === 0 ? (
          <Empty description="当前无追踪中的管理任务" />
        ) : (
          <List
            dataSource={trackedTasks}
            renderItem={(task) => {
              const meta = TASK_STATUS_META[task.status];
              const kind =
                typeof task.request?.change?.kind === 'string'
                  ? task.request.change.kind
                  : 'management';
              return (
                <List.Item>
                  <Space direction="vertical" size={4} style={{ width: '100%' }}>
                    <Space style={{ justifyContent: 'space-between', width: '100%' }}>
                      <Typography.Text strong>{kind}</Typography.Text>
                      <StatusPill tone={meta.tone}>{meta.label}</StatusPill>
                    </Space>
                    <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                      操作 ID: <MonoText copyable>{task.operation}</MonoText>
                    </Typography.Text>
                    <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                      带库: <MonoText>{task.library_serial}</MonoText> · 代次:{' '}
                      <MonoText>{task.epoch}</MonoText>
                    </Typography.Text>
                  </Space>
                </List.Item>
              );
            }}
          />
        )}
      </Drawer>
    </Layout>
  );
};

const ShellWithTracker: React.FC = () => {
  const navigate = useNavigate();
  return (
    <TaskTrackerProvider onNavigateToTasks={() => navigate('/tasks')}>
      <ShellInner />
    </TaskTrackerProvider>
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
        <ShellWithTracker />
      </LibraryProvider>
    </ConfigProvider>
  );
};

export default ConsoleLayout;
