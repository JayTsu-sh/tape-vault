import React, { useEffect, useState } from 'react';
import { Alert, Button, Checkbox, Input, Select, Space, Table, Typography } from 'antd';
import { MonoText } from '@/components/MonoText';
import { StatusPill } from '@/components/StatusPill';
import { formatUserFacingError } from '@/services/http';
import type { LogicalLibraryRecord } from '@/services/logicalLibrariesApi';
import {
  formatCapacityBytes,
  listLibraryTapes,
  resolveTapeLocationAddress,
  resolveTapeLocationKind,
  resolveTapePoolId,
  resolveTapePoolName,
  resolveTapePresence,
  resolveTapePurpose,
} from '@/services/tapesApi';
import type { EnrichedTape } from '@/services/tapesApi';

const MAX_SELECT_TAPES = 100;
export const MEDIA_CODES = [
  'L5',
  'L6',
  'L7',
  'L8',
  'L9',
  'M8',
  'JB',
  'JC',
  'JD',
  'JE',
  'JY',
  'JZ',
  'JV',
  'JK',
  'JL',
  'JM',
  'JF',
];

interface PickerProps {
  serial: string;
  namespace: string;
  logical?: LogicalLibraryRecord;
  driveSerials: ReadonlyMap<number, string>;
  mediaRestriction: string;
  selected: string[];
  setSelected: React.Dispatch<React.SetStateAction<string[]>>;
  onReady: (ready: boolean) => void;
}

export function mediaType(tape: EnrichedTape) {
  const code = tape.barcode.slice(-2);
  return tape.media_type || (MEDIA_CODES.includes(code) ? code : '未知');
}

function position(tape: EnrichedTape) {
  const labels = {
    homeslot: '存储槽',
    drive: '驱动器',
    ieslot: '运维槽位',
    robot: '机械手',
    unknown: '未知',
  };
  return [labels[resolveTapeLocationKind(tape)], resolveTapeLocationAddress(tape)].join(' ');
}

export function unavailableReason(
  tape: EnrichedTape,
  mediaRestriction: string,
  logical?: LogicalLibraryRecord,
  driveSerials?: ReadonlyMap<number, string>,
) {
  if (resolveTapePurpose(tape) === 'cleaning' || tape.media_type === 'CLN') return '清洗带';
  if (tape.media_group) return '已加入介质组 ' + tape.media_group;
  if (tape.assignment || resolveTapePoolId(tape) || resolveTapePoolName(tape)) {
    return '已分配至 ' + (resolveTapePoolName(tape) || '其他磁带池');
  }
  if (resolveTapePresence(tape) !== 'observed' || tape.observation?.owner_current === false)
    return '未确认在库';
  if (tape.blacklisted || tape.state === 'blacklisted') return '已列入黑名单';
  if (tape.offline || tape.online === false || tape.state === 'offline') return '已离线';
  if (tape.task_id || ['busy', 'reserved', 'importing'].includes(tape.status || '')) return '任务占用中';
  if (tape.disabled_reason) return tape.disabled_reason;
  if (
    (tape.state && tape.state !== 'unassigned') ||
    ['error', 'degraded', 'blacklisted', 'offline', 'assigned'].includes(tape.status || '')
  )
    return '介质状态异常';
  const kind = resolveTapeLocationKind(tape);
  if (kind === 'ieslot') return '请先从运维槽位移入存储槽';
  if (kind === 'robot') return '机械手占用中';
  if (kind !== 'homeslot' && kind !== 'drive') return '位置未知';
  const home = kind === 'drive' ? tape.location?.source_address : resolveTapeLocationAddress(tape);
  if (typeof home !== 'number') return '归位槽未知';
  if (logical) {
    if (
      (tape.logical_library_id && tape.logical_library_id !== logical.id) ||
      (!tape.logical_library_id &&
        tape.logical_library_name &&
        tape.logical_library_name !== logical.name) ||
      !logical.resources?.storage_slots?.includes(home)
    )
      return '不属于所选逻辑带库';
    if (kind === 'drive') {
      const address = resolveTapeLocationAddress(tape);
      const serial = address === null ? undefined : driveSerials?.get(address);
      if (!serial || !logical.resources.drives.includes(serial)) return '无法确认驱动器归属';
    }
  }
  if (mediaRestriction !== 'none' && !tape.barcode.endsWith(mediaRestriction)) return '不符合介质限制';
  return null;
}

export async function loadInventory(
  serial: string,
  namespace: string,
  logicalLibrary: string | undefined,
  signal: AbortSignal,
) {
  const tapes = new Map<string, EnrichedTape>();
  const cursors = new Set<string>();
  let after: string | undefined;
  do {
    const page = await listLibraryTapes(serial, namespace, {
      logicalLibrary,
      limit: 100,
      after,
      signal,
    });
    if (
      page.library_serial !== serial ||
      page.namespace !== namespace ||
      !Array.isArray(page.items) ||
      page.inventory_available === false
    ) {
      throw new Error('当前带库库存不可用，请核对带库并刷新库存');
    }
    for (const tape of page.items) {
      if (
        !tape.barcode ||
        tapes.has(tape.barcode) ||
        (tape.library_serial && tape.library_serial !== serial) ||
        (tape.namespace && tape.namespace !== namespace)
      ) {
        throw new Error('库存条码重复或带库信息不一致，请刷新库存');
      }
      tapes.set(tape.barcode, tape);
    }
    after = page.next || undefined;
    if (after) {
      if (cursors.has(after) || !page.items.length) throw new Error('库存分页异常，请刷新库存');
      cursors.add(after);
    }
  } while (after && !signal.aborted);
  return Array.from(tapes.values());
}

export function PoolTapePicker({
  serial,
  namespace,
  logical,
  driveSerials,
  mediaRestriction,
  selected,
  setSelected,
  onReady,
}: PickerProps) {
  const [rows, setRows] = useState<(EnrichedTape & { reason: string | null })[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState('');
  const [refresh, setRefresh] = useState(0);
  const [query, setQuery] = useState('');
  const [media, setMedia] = useState<string>();
  const [onlyAvailable, setOnlyAvailable] = useState(true);
  const [limitError, setLimitError] = useState(false);

  useEffect(() => {
    const controller = new AbortController();
    const { signal } = controller;
    setLoading(true);
    setError('');
    setRows([]);
    setLimitError(false);
    onReady(false);
    void loadInventory(serial, namespace, logical?.id, signal)
      .then((tapes) => {
        if (signal.aborted) return;
        const inventory = tapes.map((tape) => ({
          ...tape,
          reason: unavailableReason(tape, mediaRestriction, logical, driveSerials),
        }));
        const available = new Set(inventory.filter((t) => !t.reason).map((t) => t.barcode));
        setSelected((prev) => prev.filter((key) => available.has(key)));
        setRows(inventory);
        onReady(true);
      })
      .catch((err) => {
        if (signal.aborted) return;
        setSelected([]);
        setError(formatUserFacingError(err));
      })
      .finally(() => {
        if (!signal.aborted) setLoading(false);
      });
    return () => controller.abort();
  }, [serial, namespace, logical, driveSerials, mediaRestriction, refresh, onReady, setSelected]);

  const availableCount = rows.filter((row) => !row.reason).length;
  const terms = query
    .toUpperCase()
    .split(/[\s,，;；]+/)
    .filter(Boolean);
  const visible = rows.filter(
    (row) =>
      (!onlyAvailable || !row.reason) &&
      (!media || mediaType(row) === media) &&
      (!terms.length || terms.some((term) => row.barcode.toUpperCase().includes(term))),
  );
  const capacities = rows.filter(
    (row) => selected.includes(row.barcode) && row.usable != null && row.capacity_source !== 'unknown',
  );
  const bytes = capacities.reduce((sum, t) => sum + (t.usable ?? 0), 0);
  return (
    <Space direction="vertical" size={12} style={{ width: '100%' }}>
      <Space wrap>
        <Input
          allowClear
          aria-label="搜索磁带条码"
          placeholder="搜索条码，可粘贴多个条码"
          style={{ width: 265 }}
          value={query}
          onChange={(e) => setQuery(e.target.value)}
          onPaste={(e) => {
            const text = e.clipboardData.getData('text');
            if (/[\r\n]/.test(text)) {
              e.preventDefault();
              setQuery(text.replace(/[\r\n]+/g, ' '));
            }
          }}
        />
        <Select
          allowClear
          aria-label="筛选介质类型"
          placeholder="全部介质"
          style={{ width: 126 }}
          value={media}
          onChange={setMedia}
          options={Array.from(new Set(rows.map(mediaType))).map((value) => ({ value, label: value }))}
        />
        <Checkbox checked={onlyAvailable} onChange={(e) => setOnlyAvailable(e.target.checked)}>
          仅显示可分配
        </Checkbox>
        <Button loading={loading} onClick={() => setRefresh((n) => n + 1)}>
          刷新库存
        </Button>
      </Space>
      {error ? (
        <Alert type="error" showIcon message="库存查询失败" description={error} />
      ) : (
        <>
          <Space wrap size={18}>
            <Typography.Text>可分配 {availableCount} 盘</Typography.Text>
            <Typography.Text strong>
              已选 {selected.length} / {MAX_SELECT_TAPES} 盘
            </Typography.Text>
            {selected.length > 0 && !loading && (
              <>
                <Typography.Text type="secondary">
                  已知容量 {capacities.length ? formatCapacityBytes(bytes) : '未知'}（{capacities.length}{' '}
                  盘）
                </Typography.Text>
                <Button
                  type="link"
                  size="small"
                  onClick={() => {
                    setSelected([]);
                    setLimitError(false);
                  }}
                >
                  清空选择
                </Button>
              </>
            )}
          </Space>
          {limitError && <Alert type="warning" showIcon message="每次最多选择 100 盘，请减少勾选数量" />}
          <Table
            size="small"
            rowKey="barcode"
            loading={loading}
            dataSource={visible}
            locale={{
              emptyText: loading
                ? '正在查询库存'
                : onlyAvailable && !availableCount && rows.length
                  ? '暂无可分配磁带，取消勾选“仅显示可分配”可查看原因'
                  : rows.length
                    ? '没有符合筛选条件的磁带'
                    : '当前带库范围内暂无磁带',
            }}
            pagination={{ pageSize: 8, showSizeChanger: false, hideOnSinglePage: true }}
            rowSelection={{
              selectedRowKeys: selected,
              preserveSelectedRowKeys: true,
              getCheckboxProps: (row) => ({
                disabled: !!row.reason,
                'aria-label': '选择磁带 ' + row.barcode,
              }),
              onChange: (keys) => {
                setLimitError(keys.length > MAX_SELECT_TAPES);
                if (keys.length <= MAX_SELECT_TAPES) setSelected(keys.map(String));
              },
            }}
            columns={[
              { title: '条码', render: (_, row) => <MonoText>{row.barcode}</MonoText> },
              { title: '介质', render: (_, row) => mediaType(row) },
              { title: '位置', render: (_, row) => position(row) },
              {
                title: '容量',
                render: (_, row) =>
                  row.capacity_source === 'unknown' || row.usable == null
                    ? '未知'
                    : formatCapacityBytes(row.usable),
              },
              {
                title: '分配状态',
                render: (_, row) =>
                  row.reason ? (
                    <Typography.Text type="secondary">{row.reason}</Typography.Text>
                  ) : (
                    <StatusPill tone="ok">可分配</StatusPill>
                  ),
              },
            ]}
          />
        </>
      )}
    </Space>
  );
}
