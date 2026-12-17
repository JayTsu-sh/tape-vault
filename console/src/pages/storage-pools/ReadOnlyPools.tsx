import React, { useEffect, useState } from 'react';
import { Alert, Card, Table } from 'antd';
import { useLibraryContext } from '@/context/LibraryContext';
import { listLogicalLibraries } from '@/services/logicalLibrariesApi';
import { listLibraryPools } from '@/services/poolsApi';
import { formatCapacityBytes, resolveTapePoolId } from '@/services/tapesApi';
import { loadInventory } from '../pools/PoolTapePicker';
import { formatUserFacingError } from '@/services/http';

type Row = { key: string; name: string; capacity: string };

export default function ReadOnlyPools() {
  const { libraries, loading } = useLibraryContext();
  const [rows, setRows] = useState<Row[]>([]);
  const [error, setError] = useState('');
  const [pending, setPending] = useState(false);
  useEffect(() => {
    const controller = new AbortController();
    const { signal } = controller;
    setPending(true);
    setError('');
    setRows([]);
    Promise.allSettled(
      libraries.map(async (lib) => {
        const serial = lib.library_serial;
        if (!lib.namespace) throw Error('未获取带库目录信息');
        const namespace = lib.namespace;
        const [pools, tapes] = await Promise.all([
          listLogicalLibraries(serial, namespace, signal).then((logical) =>
            listLibraryPools(serial, namespace, logical, signal),
          ),
          loadInventory(serial, namespace, undefined, signal).catch(() => null),
        ]);
        if (pools.truncated) throw Error('存储池分页未完成');
        return pools.items.map((pool) => {
          const members = (tapes ?? []).filter((t) => resolveTapePoolId(t) === pool.id);
          const known =
            members.length &&
            members.every((t) => t.capacity_unit === 'bytes' && typeof t.usable === 'number');
          return {
            key: serial + '/' + pool.id,
            name: pool.name,
            capacity: known
              ? formatCapacityBytes(members.reduce((n, t) => n + (t.usable ?? 0), 0))
              : tapes === null ? '容量未知（库存不可用）' : '容量未知',
          };
        });
      }),
    )
      .then((result) => {
        if (signal.aborted) return;
        setRows(result.flatMap((item) => item.status === 'fulfilled' ? item.value : []));
        setError(result.flatMap((item, i) => item.status === 'rejected'
          ? [libraries[i].library_serial + ' 查询失败，' + formatUserFacingError(item.reason)]
          : []).join('。'));
      })
      .finally(() => {
        if (!signal.aborted) setPending(false);
      });
    return () => controller.abort();
  }, [libraries]);
  return (
    <Card title="存储池">
      <Alert
        type={error ? 'error' : 'info'}
        showIcon
        style={{ marginBottom: 16 }}
        message={error || '按目录中已分配磁带的容量汇总。当前接口未提供介质组和副本关系。'}
      />
      <Table<Row>
        loading={loading || pending}
        dataSource={rows}
        columns={[
          { title: '存储池', dataIndex: 'name' },
          { title: '原始容量', dataIndex: 'capacity' },
        ]}
      />
    </Card>
  );
}
