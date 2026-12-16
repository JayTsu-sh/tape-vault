import { mockMode } from '@/services/mockMode';
import { apiRequest } from '@/services/http';
import { PENDING_INTENTS_STORAGE_KEY } from '@/services/pendingIntents';
import { Popconfirm, message } from 'antd';
import React, { useMemo } from 'react';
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
  ReloadOutlined,
  SyncOutlined,
  UnorderedListOutlined,
} from '@ant-design/icons';
import { Outlet, useLocation, useNavigate } from 'umi';
import { ALL_LIBRARIES, LibraryProvider, useLibraryContext } from '@/context/LibraryContext';
import { TaskTrackerProvider, useTaskTracker } from '@/context/TaskTrackerContext';
import { MonoText } from '@/components/MonoText';
import { SharedIeDrawer } from '@/components/SharedIeDrawer';
import { StatusPill } from '@/components/StatusPill';
import type { StatusPillTone } from '@/components/StatusPill';
import type { ManagementTaskStatus } from '@/services/tasksApi';
import styles from './index.less';

const { Header, Sider, Content } = Layout;

const NAV_ITEMS: MenuProps['items'] = [
  { key: '/overview', icon: <DashboardOutlined />, label: '首页概览' },
  { key: '/libraries', icon: <DatabaseOutlined />, label: '带库' },
  { key: '/storage-pools', icon: <AppstoreOutlined />, label: '存储池' },
  { key: '/media-groups', icon: <FolderOpenOutlined />, label: '介质组' },
  { key: '/tasks', icon: <UnorderedListOutlined />, label: '任务中心' },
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
  pool: '更新存储池',
  'pool-delete': '删除存储池',
  drive: '更新驱动器设置',
};

const ShellInner: React.FC = () => {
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

  const path = location.pathname;
  const activeKey =
    ['/logical-libraries', '/drives', '/ie-slots'].includes(path) || path.startsWith('/libraries/')
      ? '/libraries'
      : path === '/tapes'
        ? '/media-groups'
        : path === '/pools'
          ? '/storage-pools'
          : path;
  const scoped = !path.startsWith('/libraries/') && !['/media-groups', '/storage-pools'].includes(path);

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
          <span className={styles['tv-header-logo']} aria-hidden="true">
            <svg width="16" height="16" viewBox="0 0 24 24" fill="none">
              <rect x="2.5" y="4.5" width="19" height="15" rx="3" stroke="currentColor" strokeWidth="2" />
              <circle cx="8.5" cy="12" r="2.25" stroke="currentColor" strokeWidth="1.9" />
              <circle cx="15.5" cy="12" r="2.25" stroke="currentColor" strokeWidth="1.9" />
              <path d="M8.5 14.25h7" stroke="currentColor" strokeWidth="1.9" strokeLinecap="round" />
            </svg>
          </span>
          <span className={styles['tv-header-title']}>Tape Vault 磁带库管理平台</span>
          {mockMode && <Tag className={styles['tv-header-badge']}>模拟环境 · 不连接真实设备</Tag>}
          {isReadOnly && <Tag className={styles['tv-header-badge']}>只读模式</Tag>}
        </div>

        <div className={styles['tv-header-controls']}>
          {scoped && (
            <div className={styles['tv-header-scope']}>
              <span className={styles['tv-header-label']}>物理带库</span>
              <Select
                aria-label="选择物理带库"
                className={styles['tv-header-select']}
                size="small"
                loading={loading}
                value={selectedLibrary ?? ALL_LIBRARIES}
                placeholder="全部物理带库"
                onChange={(value) => selectLibrary(value)}
                options={libraryOptions}
              />
            </div>
          )}
          {mockMode && (
            <Popconfirm
              title="重置全部模拟数据？"
              description="所有访问者的模拟变更将被清空，恢复初始示例。"
              okText="确认重置"
              onConfirm={async () => {
                try {
                  await apiRequest('/mock/reset', { method: 'POST' });
                  localStorage.removeItem(PENDING_INTENTS_STORAGE_KEY);
                  sessionStorage.removeItem('mock.tv_pool_create_receipts_v1');
                  sessionStorage.removeItem('mock.tv_replicated_pool_receipts_v1');
                  window.location.assign('/console/overview');
                } catch {
                  message.error('模拟数据重置失败');
                }
              }}
            >
              <Button ghost>重置模拟数据</Button>
            </Popconfirm>
          )}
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
              <Button size="small" danger type="primary" onClick={() => navigate('/tasks')}>
                待确认 {pendingCount}
              </Button>
            </Tooltip>
          )}
        </div>
      </Header>

      <Layout>
        <Sider theme="light" width={220} className={styles['tv-sider']}>
          <div className={styles['tv-sider-inner']}>
            <Menu
              mode="inline"
              selectedKeys={[activeKey]}
              items={NAV_ITEMS}
              className={styles['tv-sider-menu']}
              style={{ flex: 1 }}
              onClick={({ key }) => {
                if (key.startsWith('/')) {
                  if (selectedLibrary !== ALL_LIBRARIES) selectLibrary(ALL_LIBRARIES);
                  navigate(key);
                }
              }}
            />
          </div>
        </Sider>

        <Content className={styles['tv-content']}>
          <div className={styles['tv-content-inner']}>
            {partialFailureMessage && (
              <Alert
                className={styles['tv-global-banner']}
                type="warning"
                showIcon
                message={partialFailureMessage}
                action={
                  <Button size="small" icon={<ReloadOutlined />} onClick={() => void refreshAll()}>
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
          </div>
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
                typeof task.request?.change?.kind === 'string' ? task.request.change.kind : 'management';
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
          colorPrimary: '#2563eb',
          colorInfo: '#2563eb',
          colorSuccess: '#059669',
          colorWarning: '#d97706',
          colorError: '#e11d48',
          colorTextBase: '#0f172a',
          colorTextSecondary: '#475569',
          colorBorderSecondary: '#e2e8f0',
          colorBgLayout: '#f4f6f9',
          borderRadius: 8,
          borderRadiusLG: 10,
          borderRadiusSM: 6,
          fontSize: 13.5,
        },
        components: {
          Card: {
            borderRadiusLG: 10,
            headerFontSize: 14.5,
            headerFontSizeSM: 14,
          },
          Table: {
            headerBg: '#f8fafc',
            headerColor: '#475569',
            rowHoverBg: '#f8fafc',
            borderColor: '#f1f5f9',
            headerBorderRadius: 8,
          },
          Button: {
            borderRadius: 7,
            controlHeight: 34,
            controlHeightSM: 28,
          },
          Input: {
            borderRadius: 7,
          },
          Select: {
            borderRadius: 7,
          },
          Tag: {
            borderRadiusSM: 6,
          },
          Segmented: {
            borderRadius: 8,
            trackBg: '#f1f5f9',
          },
        },
      }}
    >
      <ShellWithProviders />
    </ConfigProvider>
  );
};

export default ConsoleLayout;
