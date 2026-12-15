import React from 'react';
import {
  Button,
  Card,
  Col,
  Row,
  Space,
  Table,
  Tag,
  Tooltip,
  Typography,
} from 'antd';
import type { ColumnsType } from 'antd/es/table';
import {
  AppstoreOutlined,
  ClusterOutlined,
  DatabaseOutlined,
  HddOutlined,
  ReloadOutlined,
  UnorderedListOutlined,
} from '@ant-design/icons';
import { useNavigate } from 'umi';
import { useLibraryContext } from '@/context/LibraryContext';
import { MonoText } from '@/components/MonoText';
import { StatusPill } from '@/components/StatusPill';
import type { LibrarySummary } from '@/services/types';

const ResourcesPage: React.FC = () => {
  const navigate = useNavigate();
  const {
    cluster,
    libraries,
    selectedLibrary,
    namespace,
    epoch,
    ready,
    readyMode,
    isReadOnly,
    loading,
    selectLibrary,
    refreshAll,
  } = useLibraryContext();

  const jumpTo = (path: string, librarySerial?: string) => {
    if (librarySerial && librarySerial !== selectedLibrary) {
      selectLibrary(librarySerial);
    }
    navigate(path);
  };

  const columns: ColumnsType<LibrarySummary> = [
    {
      title: '物理带库序列号',
      dataIndex: 'library_serial',
      key: 'library_serial',
      render: (serial: string) => (
        <Space size={6}>
          <MonoText copyable>{serial}</MonoText>
          {cluster?.default_library === serial && <Tag color="blue">默认</Tag>}
          {selectedLibrary === serial && <Tag color="geekblue">当前</Tag>}
        </Space>
      ),
    },
    {
      title: '型号',
      dataIndex: 'model',
      key: 'model',
      render: (model?: string) => model || '-',
    },
    {
      title: '目录命名空间',
      dataIndex: 'namespace',
      key: 'namespace',
      render: (ns?: string | null) =>
        ns ? (
          <Tooltip title={ns}>
            <MonoText>{ns.length > 18 ? `${ns.slice(0, 8)}...${ns.slice(-6)}` : ns}</MonoText>
          </Tooltip>
        ) : (
          '-'
        ),
    },
    {
      title: '驱动器 / 磁带',
      key: 'counts',
      render: (_, record) => (
        <span>
          {record.num_of_drives ?? 0} 驱动器 / {record.num_of_volumes ?? 0} 磁带
        </span>
      ),
    },
    {
      title: '活动节点',
      dataIndex: 'active_node',
      key: 'active_node',
      render: (node?: number | null) => (node !== null && node !== undefined ? `Node ${node}` : '-'),
    },
    {
      title: '执行器状态',
      key: 'executor_ready',
      render: (_, record) => {
        if (record.executor_ready === true) {
          return <StatusPill tone="ok">就绪</StatusPill>;
        }
        if (record.executor_ready === false) {
          return <StatusPill tone="warning">未就绪</StatusPill>;
        }
        return <StatusPill tone="neutral">{record.execution_readiness || '未知'}</StatusPill>;
      },
    },
    {
      title: '快捷跳转',
      key: 'actions',
      render: (_, record) => (
        <Space size={4} wrap>
          <Button
            size="small"
            type="link"
            onClick={() => jumpTo('/drives', record.library_serial)}
          >
            驱动器
          </Button>
          <Button
            size="small"
            type="link"
            onClick={() => jumpTo('/pools', record.library_serial)}
          >
            存储池
          </Button>
          <Button
            size="small"
            type="link"
            onClick={() => jumpTo('/tapes', record.library_serial)}
          >
            磁带
          </Button>
          <Button
            size="small"
            type="link"
            onClick={() => jumpTo('/tasks', record.library_serial)}
          >
            管理任务
          </Button>
        </Space>
      ),
    },
  ];

  const vips = cluster?.vips ?? [];

  return (
    <Space direction="vertical" size={16} style={{ width: '100%' }}>
      <div
        style={{
          display: 'flex',
          alignItems: 'center',
          justifyContent: 'space-between',
        }}
      >
        <div>
          <Typography.Title level={4} style={{ margin: 0 }}>
            资源总览
          </Typography.Title>
          <Typography.Text type="secondary">
            集群健康状态、物理带库库存摘要与快捷运维入口
          </Typography.Text>
        </div>
        <Button icon={<ReloadOutlined />} loading={loading} onClick={() => void refreshAll()}>
          刷新
        </Button>
      </div>

      <Row gutter={[16, 16]}>
        <Col xs={24} sm={12} lg={6}>
          <Card
            size="small"
            style={{ borderColor: '#e0e7ef', borderRadius: 6, height: '100%' }}
            title="集群角色与共识"
          >
            <Space direction="vertical" size={6} style={{ width: '100%' }}>
              <div>
                <StatusPill tone={cluster?.role === 'Leader' ? 'ok' : 'neutral'}>
                  {cluster?.role ?? '未知'}
                </StatusPill>
              </div>
              <Typography.Text type="secondary">
                节点 ID: <MonoText>{cluster?.id ?? '-'}</MonoText> / Leader:{' '}
                <MonoText>{cluster?.leader ?? '-'}</MonoText>
              </Typography.Text>
              <Typography.Text type="secondary">
                Term: <MonoText>{cluster?.term ?? '-'}</MonoText> / Applied:{' '}
                <MonoText>{cluster?.applied_index ?? '-'}</MonoText>
              </Typography.Text>
            </Space>
          </Card>
        </Col>

        <Col xs={24} sm={12} lg={6}>
          <Card
            size="small"
            style={{ borderColor: '#e0e7ef', borderRadius: 6, height: '100%' }}
            title="服务就绪状态 (/readyz)"
          >
            <Space direction="vertical" size={6} style={{ width: '100%' }}>
              <div>
                {ready === null ? (
                  <StatusPill tone="neutral">检测中</StatusPill>
                ) : ready ? (
                  <StatusPill tone={isReadOnly ? 'warning' : 'ok'}>
                    {isReadOnly ? '只读就绪' : '就绪'}
                  </StatusPill>
                ) : (
                  <StatusPill tone="error">未就绪 / 降级</StatusPill>
                )}
              </div>
              <Typography.Text type="secondary">
                模式: <MonoText>{readyMode ?? '-'}</MonoText>
              </Typography.Text>
              <Typography.Text type="secondary">
                物理带库数: <MonoText>{libraries.length}</MonoText>
              </Typography.Text>
            </Space>
          </Card>
        </Col>

        <Col xs={24} sm={12} lg={6}>
          <Card
            size="small"
            style={{ borderColor: '#e0e7ef', borderRadius: 6, height: '100%' }}
            title="高可用 VIP"
          >
            {vips.length === 0 ? (
              <Typography.Text type="secondary">未配置 VIP</Typography.Text>
            ) : (
              <Space direction="vertical" size={4} style={{ width: '100%' }}>
                {vips.map((vip) => (
                  <div key={`${vip.address}-${vip.token}`}>
                    <MonoText>{vip.address}</MonoText>{' '}
                    <Typography.Text type="secondary">
                      {vip.holder ? `(Node ${vip.holder.node})` : '(未持有)'}
                    </Typography.Text>
                  </div>
                ))}
              </Space>
            )}
          </Card>
        </Col>

        <Col xs={24} sm={12} lg={6}>
          <Card
            size="small"
            style={{ borderColor: '#e0e7ef', borderRadius: 6, height: '100%' }}
            title="当前物理带库上下文"
          >
            <Space direction="vertical" size={4} style={{ width: '100%' }}>
              <div>
                物理带库: <MonoText>{selectedLibrary ?? '-'}</MonoText>
              </div>
              <div>
                管理代次: <MonoText>{epoch ?? '-'}</MonoText>
              </div>
              <div style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                命名空间:{' '}
                <Tooltip title={namespace ?? ''}>
                  <MonoText>{namespace ?? '-'}</MonoText>
                </Tooltip>
              </div>
            </Space>
          </Card>
        </Col>
      </Row>

      <Card
        size="small"
        style={{ borderColor: '#e0e7ef', borderRadius: 6 }}
        title="快捷运维入口（当前物理带库）"
        data-testid="quick-jump-actions"
      >
        <Space wrap>
          <Button icon={<HddOutlined />} onClick={() => jumpTo('/drives')}>
            驱动器与节点
          </Button>
          <Button icon={<DatabaseOutlined />} onClick={() => jumpTo('/pools')}>
            存储池
          </Button>
          <Button icon={<AppstoreOutlined />} onClick={() => jumpTo('/tapes')}>
            磁带管理
          </Button>
          <Button icon={<UnorderedListOutlined />} onClick={() => jumpTo('/tasks')}>
            管理任务
          </Button>
          <Button icon={<ClusterOutlined />} onClick={() => jumpTo('/libraries')}>
            物理带库详情
          </Button>
        </Space>
      </Card>

      <Card
        size="small"
        className="tv-table-card"
        style={{ borderColor: '#e0e7ef', borderRadius: 6 }}
        title="物理带库汇总"
      >
        <Table<LibrarySummary>
          rowKey="library_serial"
          loading={loading}
          columns={columns}
          dataSource={libraries}
          pagination={false}
          size="middle"
          locale={{ emptyText: '暂无已配置的物理带库' }}
        />
      </Card>
    </Space>
  );
};

export default ResourcesPage;
