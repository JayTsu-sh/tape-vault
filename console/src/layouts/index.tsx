import React, { useMemo, useState } from 'react';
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
  Tag,
  Tooltip,
  Typography,
} from 'antd';
import type { MenuProps } from 'antd';
import zhCN from 'antd/locale/zh_CN';
import {
  AppstoreOutlined,
  DashboardOutlined,
  DatabaseOutlined,
  FolderOpenOutlined,
  HddOutlined,
  SwapOutlined,
  MenuFoldOutlined,
  MenuUnfoldOutlined,
  PartitionOutlined,
  ReloadOutlined,
  SyncOutlined,
  UnorderedListOutlined,
} from '@ant-design/icons';
import { Outlet, useLocation, useNavigate } from 'umi';
import {
  ALL_LIBRARIES,
  LibraryProvider,
  useLibraryContext,
} from '@/context/LibraryContext';
import { TaskTrackerProvider, useTaskTracker } from '@/context/TaskTrackerContext';
import { MonoText } from '@/components/MonoText';
import { SharedIeDrawer } from '@/components/SharedIeDrawer';
import { StatusPill } from '@/components/StatusPill';
import type { StatusPillTone } from '@/components/StatusPill';
import type { ManagementTaskStatus } from '@/services/tasksApi';
import styles from './index.less';

const { Header, Sider, Content } = Layout;

const ROUTE_KEYS = [
  '/overview',
  '/libraries',
  '/logical-libraries',
  '/drives',
  '/ie-slots',
  '/tapes',
  '/pools',
  '/tasks',
] as const;

const NAV_ITEMS: MenuProps['items'] = [
  {
    key: '/overview',
    icon: <DashboardOutlined />,
    label: '首页概览',
  },
  {
    key: 'sub-libraries',
    icon: <DatabaseOutlined />,
    label: '带库管理',
    children: [
      { key: '/libraries', icon: <DatabaseOutlined />, label: '物理带库' },
      { key: '/logical-libraries', icon: <PartitionOutlined />, label: '逻辑带库' },
      { key: '/drives', icon: <HddOutlined />, label: '驱动器' },
      { key: '/ie-slots', icon: <SwapOutlined />, label: '进出口管理' },
    ],
  },
  {
    key: 'sub-media',
    icon: <FolderOpenOutlined />,
    label: '介质管理',
    children: [
      { key: '/tapes', icon: <AppstoreOutlined />, label: '磁带' },
      { key: '/pools', icon: <DatabaseOutlined />, label: '磁带池' },
    ],
  },
  {
    key: '/tasks',
    icon: <UnorderedListOutlined />,
    label: '任务中心',
  },
];

const TASK_STATUS_META: Record<ManagementTaskStatus, { label: string; tone: StatusPillTone }> = {
  queued: { label: '排队中', tone: 'neutral' },
  running: { label: '执行中', tone: 'warning' },
  succeeded: { label: '成功', tone: 'ok' },
  failed: { label: '失败', tone: 'error' },
  cancelled: { label: '已取消', tone: 'neutral' },
};

const TASK_KIND_LABELS: Record<string, string> = {
  'library-rescan': '重新盘点物理带库',
  'media-move': '移动磁带',
  'media-assign': '初始化并分配磁带',
  'media-unassign': '取消分配磁带',
  'media-import': '导入已有数据',
  'media-validate': '校验磁带',
  'media-online': '上线磁带',
  'media-reclaim': '空间回收',
  tape: '更新磁带状态',
  pool: '更新磁带池',
  'pool-delete': '删除磁带池',
  drive: '更新驱动器设置',
};

const ShellInner: React.FC = () => {
  const [collapsed, setCollapsed] = useState(false);
  const [openKeys, setOpenKeys] = useState<string[]>(['sub-libraries', 'sub-media']);
  const location = useLocation();
  const navigate = useNavigate();
  const {
    libraries,
    selectedLibrary,
    isReadOnly,
    banner,
    partialFailureMessage,
    loading,
    selectLibrary,
    refreshAll,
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
    ROUTE_KEYS.find((route) => location.pathname.startsWith(route)) ?? '/overview';

  const libraryOptions = useMemo(
    () => [
      {
        value: ALL_LIBRARIES,
        label: '全部物理带库',
      },
      ...libraries.map((lib) => {
        const hasAlias = Boolean(lib.name && lib.name !== lib.library_serial);
        return {
          value: lib.library_serial,
          label: hasAlias ? (
            <Space size={6}>
              <span>{lib.name}</span>
              <MonoText>{lib.library_serial}</MonoText>
            </Space>
          ) : (
            <MonoText>{lib.library_serial}</MonoText>
          ),
        };
      }),
    ],
    [libraries],
  );

  return (
    <Layout className={styles['tv-shell']}>
      <Header className={styles['tv-header']}>
        <div className={styles['tv-header-brand']}>
          <span className={styles['tv-header-title']}>Tape Vault 磁带库管理平台</span>
          {isReadOnly && <Tag color="gold">只读模式</Tag>}
        </div>

        <div className={styles['tv-header-controls']}>
          <span className={styles['tv-header-label']}>物理带库:</span>
          <Select
            aria-label="选择物理带库"
            style={{ minWidth: 210 }}
            size="middle"
            loading={loading}
            value={selectedLibrary ?? ALL_LIBRARIES}
            placeholder="全部物理带库"
            onChange={(value) => selectLibrary(value)}
            options={libraryOptions}
          />
          <Badge count={activeCount} size="small" offset={[-2, 2]}>
            <Button
              size="middle"
              className={styles['tv-header-task-btn']}
              icon={<SyncOutlined spin={activeCount > 0} />}
              onClick={openDrawer}
            >
              操作跟踪
            </Button>
          </Badge>
          {pendingCount > 0 && (
            <Tooltip title="存在结果待确认的操作，请前往任务中心核对">
              <Button
                size="small"
                danger
                type="primary"
                onClick={() => navigate('/tasks')}
              >
                待确认 {pendingCount}
              </Button>
            </Tooltip>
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
              openKeys={collapsed ? undefined : openKeys}
              onOpenChange={(keys) => setOpenKeys(keys)}
              items={NAV_ITEMS}
              className={styles['tv-sider-menu']}
              style={{ flex: 1 }}
              onClick={({ key }) => {
                if (key.startsWith('/')) {
                  navigate(key);
                }
              }}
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
          {partialFailureMessage && (
            <Alert
              className={styles['tv-global-banner']}
              type="warning"
              showIcon
              message={partialFailureMessage}
              action={
                <Button
                  size="small"
                  icon={<ReloadOutlined />}
                  onClick={() => void refreshAll()}
                >
                  重新加载
                </Button>
              }
            />
          )}
          {banner && (
            <Alert
              className={styles['tv-global-banner']}
              type={banner.severity}
              showIcon
              closable
              onClose={dismissBanner}
              message={banner.message}
              description={banner.detail}
            />
          )}
          <Outlet />
        </Content>
      </Layout>

      <Drawer
        title="操作跟踪"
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
              前往任务中心
            </Button>
          </Space>
        }
      >
        <Typography.Paragraph type="secondary">
          这里只显示本次会话跟踪的操作。查看带库的全部任务，请前往任务中心。
        </Typography.Paragraph>
        {trackedTasks.length === 0 ? (
          <Empty description="本次会话暂无跟踪记录" />
        ) : (
          <List
            dataSource={trackedTasks}
            renderItem={(task) => {
              const meta = TASK_STATUS_META[task.status];
              const rawKind =
                typeof task.request?.change?.kind === 'string'
                  ? task.request.change.kind
                  : 'management';
              const kindLabel = TASK_KIND_LABELS[rawKind] ?? '管理任务';
              return (
                <List.Item>
                  <Space direction="vertical" size={4} style={{ width: '100%' }}>
                    <Space style={{ justifyContent: 'space-between', width: '100%' }}>
                      <Typography.Text strong>{kindLabel}</Typography.Text>
                      <StatusPill tone={meta.tone}>{meta.label}</StatusPill>
                    </Space>
                    <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                      任务编号：<MonoText copyable>{task.operation}</MonoText>
                    </Typography.Text>
                    <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                      物理带库：<MonoText>{task.library_serial}</MonoText>
                    </Typography.Text>
                  </Space>
                </List.Item>
              );
            }}
          />
        )}
      </Drawer>

      <SharedIeDrawer />
    </Layout>
  );
};

const ShellWithProviders: React.FC = () => {
  const navigate = useNavigate();
  return (
    <LibraryProvider onNavigate={(path) => navigate(path)}>
      <TaskTrackerProvider onNavigateToTasks={() => navigate('/tasks')}>
        <ShellInner />
      </TaskTrackerProvider>
    </LibraryProvider>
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
      <ShellWithProviders />
    </ConfigProvider>
  );
};

export default ConsoleLayout;
