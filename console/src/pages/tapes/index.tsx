import React, { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import {
  Alert,
  Button,
  Card,
  Dropdown,
  Input,
  Segmented,
  Select,
  Space,
  Table,
  Tag,
  Tooltip,
  Typography,
  message,
} from 'antd';
import type { ColumnsType } from 'antd/es/table';
import type { MenuProps } from 'antd';
import { DownOutlined } from '@ant-design/icons';
import { MonoText } from '@/components/MonoText';
import { PageHeaderBar } from '@/components/PageHeaderBar';
import { StatusPill } from '@/components/StatusPill';
import { ALL_LIBRARIES, useLibraryContext } from '@/context/LibraryContext';
import { useTaskTracker } from '@/context/TaskTrackerContext';
import { formatUserFacingError } from '@/services/http';
import type { SubmitStatefulActionParams } from '@/services/pendingIntents';
import {
  formatCapacityDisplay,
  getTapeLibrarySerial,
  getTapeRowKey,
  isTapeInSharedIe,
  isTapeOwnedByOtherLogicalLibrary,
  listFilterLogicalLibraries,
  listFilterPools,
  listLibraryTapes,
  listPoolTapes,
  listTapesAcrossLibraries,
  resolveTapeLocationAddress,
  resolveTapeLocationKind,
  resolveTapeLogicalLibraryId,
  resolveTapeLogicalLibraryName,
  resolveTapePoolId,
  resolveTapePoolName,
  resolveTapePresence,
  resolveTapePurpose,
} from '@/services/tapesApi';
import type {
  CapacityUnit,
  EnrichedTape,
  TapeLogicalLibrarySummary,
  TapePoolSummary,
} from '@/services/tapesApi';
import { TapeActionDrawers } from './TapeActionDrawers';
import {
  formatTapeLocation,
  getTapeOnlineMeta,
  getTapePresenceMeta,
  TapeDetailDrawer,
} from './TapeDetailDrawer';
import type { TapeActionType } from './TapeDetailDrawer';

type PurposeFilterValue = 'all' | 'data' | 'cleaning';
type PooledFilterValue = 'all' | 'pooled' | 'unpooled';
type OnlineFilterValue = 'all' | 'online' | 'offline' | 'blacklisted';
type LocationFilterValue = 'all' | 'homeslot' | 'drive' | 'ieslot' | 'unknown';

interface ActionTargetState {
  type: TapeActionType;
  tape: EnrichedTape;
  librarySerial: string;
  namespace: string;
  epoch: number | null;
  pools: TapePoolSummary[];
}

const TapesPage: React.FC = () => {
  const {
    libraries,
    selectedLibrary,
    isAllLibraries,
    selectedLibrarySerial,
    activeLibrary,
    namespace,
    epoch,
    contextsByLibrary,
    contextLoading,
    isReadOnly,
    selectLibrary,
    getContextForLibrary,
    openSharedIeDrawer,
  } = useLibraryContext();
  const { submitManagedMutation, subscribeTaskTerminal } = useTaskTracker();
  const [msgApi, msgContextHolder] = message.useMessage();

  // 8 Filters state
  const [selectedLogicalLibrary, setSelectedLogicalLibrary] = useState<string>('');
  const [selectedPool, setSelectedPool] = useState<string>('');
  const [searchText, setSearchText] = useState<string>('');
  const [presenceFilter, setPresenceFilter] = useState(() => {
    const initial = new URLSearchParams(window.location.search).get('presence');
    return initial === 'observed' || initial === 'not_observed' ? initial : 'all';
  });
  const [purposeFilter, setPurposeFilter] = useState<PurposeFilterValue>('all');
  const [pooledFilter, setPooledFilter] = useState<PooledFilterValue>('all');
  const [onlineFilter, setOnlineFilter] = useState<OnlineFilterValue>('all');
  const [locationFilter, setLocationFilter] = useState<LocationFilterValue>('all');
  const [unit, setUnit] = useState<CapacityUnit>('decimal');

  // Filter dropdown options (scoped to selected physical library)
  const [poolScopeReady, setPoolScopeReady] = useState<string | null>(null);
  const [pools, setPools] = useState<TapePoolSummary[]>([]);
  const [logicalLibraries, setLogicalLibraries] = useState<TapeLogicalLibrarySummary[]>([]);

  // Inventory list & pagination state
  const [tapes, setTapes] = useState<EnrichedTape[]>([]);
  const [loading, setLoading] = useState<boolean>(false);
  const [listError, setListError] = useState<string | null>(null);
  const [partialFailureInfo, setPartialFailureInfo] = useState<{
    loadedCount: number;
    totalCount: number;
    failedSerials: string[];
  } | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);
  const [cursorStack, setCursorStack] = useState<Array<string | undefined>>([undefined]);
  const [nextCursor, setNextCursor] = useState<string | null>(null);
  const [pageRefreshedAt, setPageRefreshedAt] = useState<string | null>(null);

  // Detail drawer & action drawers state
  const [detailTape, setDetailTape] = useState<EnrichedTape | null>(null);
  const [activeAction, setActiveAction] = useState<ActionTargetState | null>(null);
  const [submitting, setSubmitting] = useState<boolean>(false);

  const currentCursor = cursorStack[cursorStack.length - 1];
  const actionScopeRef = useRef(0);
  const actionAbortRef = useRef<AbortController | null>(null);
  useEffect(() => () => actionAbortRef.current?.abort(), []);
  const fetchSeqRef = useRef<number>(0);
  const llSeqRef = useRef<number>(0);
  const poolSeqRef = useRef<number>(0);

  const libraryNameMap = useMemo(() => {
    const map = new Map<string, string>();
    libraries.forEach((lib) => {
      const display =
        lib.name && lib.name !== lib.library_serial ? `${lib.name} (${lib.library_serial})` : lib.library_serial;
      map.set(lib.library_serial, display);
    });
    return map;
  }, [libraries]);

  const getLibraryDisplay = useCallback(
    (serial?: string | null): string => {
      if (!serial) {
        return '—';
      }
      return libraryNameMap.get(serial) ?? serial;
    },
    [libraryNameMap],
  );

  // Reset filters, cursors, and drawers when active physical library changes (AC02)
  useLayoutEffect(() => {
    actionScopeRef.current++;
    actionAbortRef.current?.abort();
    fetchSeqRef.current += 1;
    llSeqRef.current += 1;
    poolSeqRef.current += 1;
    setSelectedPool('');
    setSelectedLogicalLibrary('');
    setLogicalLibraries([]);
    setPools([]);
    setTapes([]);
    setCursorStack([undefined]);
    setNextCursor(null);
    setListError(null);
    setPartialFailureInfo(null);
    setDetailTape(null);
    setActiveAction(null);
    setActionError(null);
  }, [selectedLibrary, namespace]);

  // Load logical libraries dropdown for concrete physical library (discarding stale responses)
  useEffect(() => {
    if (!selectedLibrarySerial || !namespace) {
      setLogicalLibraries([]);
      return undefined;
    }
    const seq = ++llSeqRef.current;
    const controller = new AbortController();
    void listFilterLogicalLibraries(selectedLibrarySerial, namespace, controller.signal)
      .then((res) => {
        if (!controller.signal.aborted && llSeqRef.current === seq) {
          setLogicalLibraries(res.items ?? []);
        }
      })
      .catch(() => {
        if (!controller.signal.aborted && llSeqRef.current === seq) {
          setLogicalLibraries([]);
        }
      });
    return () => controller.abort();
  }, [selectedLibrarySerial, namespace]);

  // Load pools dropdown for concrete physical library & optional logical library
  useEffect(() => {
    if (!selectedLibrarySerial || !namespace) {
      setPools([]);
      return undefined;
    }
    const seq = ++poolSeqRef.current;
    const controller = new AbortController();
    void listFilterPools(
      selectedLibrarySerial,
      namespace,
      selectedLogicalLibrary || undefined,
      controller.signal,
    )
      .then((res) => {
        if (!controller.signal.aborted && poolSeqRef.current === seq) {
          if (res.library_serial !== selectedLibrarySerial || res.namespace !== namespace ||
              (res.logical_library != null && res.logical_library !== selectedLogicalLibrary)) {
            setPools([]);
            return;
          }
          setPoolScopeReady(JSON.stringify([selectedLibrarySerial, namespace, selectedLogicalLibrary]));
          setPools((res.items ?? []).filter((pool) =>
            !pool.logical_library_id || !selectedLogicalLibrary || pool.logical_library_id === selectedLogicalLibrary,
          ).map((pool) => ({
            ...pool, logical_library_id: selectedLogicalLibrary || pool.logical_library_id,
          })));
        }
      })
      .catch(() => {
        if (!controller.signal.aborted && poolSeqRef.current === seq) {
          setPools([]);
        }
      });
    return () => controller.abort();
  }, [selectedLibrarySerial, namespace, selectedLogicalLibrary]);

  const fetchTapes = useCallback(
    async (signal?: AbortSignal) => {
      const seq = ++fetchSeqRef.current;
      setLoading(true);
      setListError(null);
      setPartialFailureInfo(null);

      try {
        if (isAllLibraries) {
          if (libraries.length === 0) {
            if (!signal?.aborted && fetchSeqRef.current === seq) {
              setTapes([]);
              setNextCursor(null);
              setPageRefreshedAt(new Date().toISOString());
            }
            return;
          }

          // Resolve namespaces across all physical libraries
          const failedContextSerials: string[] = [];
          const targets: Array<{ library_serial: string; namespace: string }> = [];

          const ctxResults = await Promise.allSettled(
            libraries.map(async (lib) => {
              const existingNs =
                contextsByLibrary[lib.library_serial]?.namespace ?? lib.namespace ?? null;
              if (existingNs) {
                return { library_serial: lib.library_serial, namespace: existingNs };
              }
              const ctx = await getContextForLibrary(lib.library_serial);
              if (!ctx?.namespace) {
                throw new Error('未能获取物理带库上下文');
              }
              return { library_serial: lib.library_serial, namespace: ctx.namespace };
            }),
          );

          if (signal?.aborted || fetchSeqRef.current !== seq) {
            return;
          }

          ctxResults.forEach((res, idx) => {
            const serial = libraries[idx].library_serial;
            if (res.status === 'fulfilled') {
              targets.push(res.value);
            } else {
              failedContextSerials.push(serial);
            }
          });

          if (targets.length === 0) {
            if (!signal?.aborted && fetchSeqRef.current === seq) {
              setTapes([]);
              setListError('所有物理带库均加载失败，请稍后刷新重试');
            }
            return;
          }

          const crossResult = await listTapesAcrossLibraries(targets, {
            after: currentCursor ? JSON.parse(currentCursor) : undefined,
            limit: 100,
            signal,
          });

          if (signal?.aborted || fetchSeqRef.current !== seq) {
            return;
          }

          const allFailed = [
            ...failedContextSerials,
            ...crossResult.failedLibraries.map((f) => f.library_serial),
          ];
          if (allFailed.length > 0) {
            setPartialFailureInfo({
              loadedCount: crossResult.loadedLibraries.length,
              totalCount: libraries.length,
              failedSerials: allFailed,
            });
          }

          setTapes(crossResult.items);
          setNextCursor(crossResult.hasMore ? JSON.stringify(crossResult.nextByLibrary) : null);
          setPageRefreshedAt(new Date().toISOString());
          return;
        }

        if (!selectedLibrarySerial || !namespace) {
          if (!signal?.aborted && fetchSeqRef.current === seq) {
            setTapes([]);
            setNextCursor(null);
          }
          return;
        }

        const res = selectedPool
          ? await listPoolTapes(selectedLibrarySerial, namespace, selectedPool, {
              logicalLibrary: selectedLogicalLibrary || undefined,
              after: currentCursor,
              limit: 100,
              signal,
            })
          : await listLibraryTapes(selectedLibrarySerial, namespace, {
              logicalLibrary: selectedLogicalLibrary || undefined,
              after: currentCursor,
              limit: 100,
              signal,
            });

        if (signal?.aborted || fetchSeqRef.current !== seq) {
          return;
        }

        const taggedItems = (res.items ?? []).map((item) => ({
          ...item,
          library_serial: item.library_serial || item.library || selectedLibrarySerial,
        }));
        setTapes(taggedItems);
        setNextCursor(res.next ?? null);
        setPageRefreshedAt(new Date().toISOString());
      } catch (err) {
        if (!signal?.aborted && fetchSeqRef.current === seq) {
          setTapes([]);
          setNextCursor(null);
          setDetailTape(null);
          setActiveAction(null);
          setListError(formatUserFacingError(err));
        }
      } finally {
        if (!signal?.aborted && fetchSeqRef.current === seq) {
          setLoading(false);
        }
      }
    },
    [
      isAllLibraries,
      libraries,
      contextsByLibrary,
      getContextForLibrary,
      selectedLibrarySerial,
      namespace,
      selectedPool,
      selectedLogicalLibrary,
      currentCursor,
    ],
  );

  useEffect(() => {
    const controller = new AbortController();
    void fetchTapes(controller.signal);
    return () => controller.abort();
  }, [fetchTapes]);

  // Auto-refresh list when a tracked management task reaches terminal state
  useEffect(() => {
    return subscribeTaskTerminal((task) => {
      if (isAllLibraries || task.library_serial === selectedLibrarySerial) {
        void fetchTapes();
      }
    });
  }, [subscribeTaskTerminal, isAllLibraries, selectedLibrarySerial, fetchTapes]);

  const handleSubmitMutation = useCallback(
    async (params: SubmitStatefulActionParams) => {
      setSubmitting(true);
      setActionError(null);
      try {
        const outcome = await submitManagedMutation(params);
        if (outcome.outcome === 'confirmed') {
          msgApi.info('已提交，可前往任务中心查看进度');
        }
      } catch (err) {
        setActionError(formatUserFacingError(err));
      } finally {
        setSubmitting(false);
      }
    },
    [submitManagedMutation, msgApi],
  );

  const handleTriggerAction = useCallback(
    async (action: TapeActionType, tape: EnrichedTape) => {
      const requestSeq = ++actionScopeRef.current;
      actionAbortRef.current?.abort();
      const controller = new AbortController();
      actionAbortRef.current = controller;
      if (resolveTapePurpose(tape) === 'cleaning') {
        setActionError('清洗带不支持数据带操作');
        return;
      }

      const targetSerial = getTapeLibrarySerial(tape, selectedLibrarySerial);
      if (!targetSerial) {
        setActionError('无法识别该磁带所属物理带库，请刷新后重试');
        return;
      }

      let targetNamespace =
        targetSerial === selectedLibrarySerial
          ? namespace
          : (contextsByLibrary[targetSerial]?.namespace ?? null);
      let targetEpoch =
        targetSerial === selectedLibrarySerial
          ? epoch
          : (contextsByLibrary[targetSerial]?.window?.accepting ?? null);

      if (!targetNamespace || targetEpoch === null) {
        try {
          const ctx = await getContextForLibrary(targetSerial);
          targetNamespace = ctx?.namespace ?? targetNamespace;
          targetEpoch = ctx?.window?.accepting ?? targetEpoch;
        } catch (err) {
          if (requestSeq === actionScopeRef.current) setActionError(formatUserFacingError(err));
          return;
        }
      }

      if (requestSeq !== actionScopeRef.current) return;
      if (!targetNamespace || (tape.namespace && tape.namespace !== targetNamespace)) {
        setActionError('当前物理带库操作环境尚未就绪，请稍后重试');
        return;
      }

      const needsPool = action === 'assign' || action === 'import';
      if (needsPool && !isAllLibraries && targetSerial === selectedLibrarySerial &&
          poolScopeReady !== JSON.stringify([targetSerial, targetNamespace, selectedLogicalLibrary])) {
        setActionError('当前范围的磁带池尚未核对，请稍后重试');
        return;
      }
      let targetPools = pools;
      if (
        (action === 'assign' || action === 'import') &&
        (isAllLibraries || targetSerial !== selectedLibrarySerial)
      ) {
        try {
          const poolRes = await listFilterPools(targetSerial, targetNamespace, undefined, controller.signal);
          targetPools = poolRes.items ?? [];
        } catch {
          targetPools = [];
        }
      }

      if (requestSeq !== actionScopeRef.current) return;
      setActionError(null);
      setActiveAction({
        type: action,
        tape,
        librarySerial: targetSerial,
        namespace: targetNamespace,
        epoch: targetEpoch,
        pools: targetPools,
      });
    },
    [
      selectedLibrarySerial,
      namespace,
      epoch,
      contextsByLibrary,
      getContextForLibrary,
      poolScopeReady,
      selectedLogicalLibrary,
      pools,
      isAllLibraries,
    ],
  );

  const allowedPoolIdsForActiveLL = useMemo(() => {
    if (!selectedLogicalLibrary) {
      return null;
    }
    return new Set(pools.map((p) => p.id));
  }, [selectedLogicalLibrary, pools]);

  const filteredTapes = useMemo(() => {
    const keyword = searchText.trim().toLowerCase();
    const activeLL =
      selectedLogicalLibrary && !selectedPool
        ? logicalLibraries.find((ll) => ll.id === selectedLogicalLibrary)
        : undefined;
    const allowedStorageSlots = activeLL?.resources?.storage_slots
      ? new Set(activeLL.resources.storage_slots)
      : null;
    const allowedDrives = activeLL?.resources?.drives ? new Set(activeLL.resources.drives) : null;

    return tapes.filter((tape) => {
      if (presenceFilter !== 'all' && resolveTapePresence(tape) !== presenceFilter) {
        return false;
      }
      const poolId = resolveTapePoolId(tape);
      const poolName = resolveTapePoolName(tape) ?? '';
      const purpose = resolveTapePurpose(tape);
      const locKind = resolveTapeLocationKind(tape);
      const inSharedIe = locKind === 'ieslot';

      // Logical library filter:
      // Keep tapes in Shared I/E visible (with original A1 ownership preserved, AC15!),
      // and keep tapes belonging to this logical library's pools, storage slots, or drives.
      if (selectedLogicalLibrary && !selectedPool && !inSharedIe) {
        const explicitLl = resolveTapeLogicalLibraryId(tape);
        if (explicitLl) {
          if (explicitLl !== selectedLogicalLibrary) {
            return false;
          }
        } else if (poolId) {
          if (allowedPoolIdsForActiveLL && !allowedPoolIdsForActiveLL.has(poolId)) {
            return false;
          }
        } else {
          const addr = resolveTapeLocationAddress(tape);
          const locDrive =
            tape.location && typeof tape.location.drive_serial === 'string'
              ? tape.location.drive_serial
              : tape.location && typeof tape.location.serial === 'string'
                ? tape.location.serial
                : null;
          const inStorageSlot =
            locKind === 'homeslot' &&
            typeof addr === 'number' &&
            Boolean(allowedStorageSlots?.has(addr));
          const inDrive = locKind === 'drive' && Boolean(locDrive && allowedDrives?.has(locDrive));
          if ((allowedStorageSlots || allowedDrives) && !inStorageSlot && !inDrive) {
            return false;
          }
        }
      }

      // Purpose filter
      if (purposeFilter !== 'all' && purpose !== purposeFilter) {
        return false;
      }

      // Pooled filter
      if (pooledFilter === 'pooled' && !poolId) {
        return false;
      }
      if (pooledFilter === 'unpooled' && poolId) {
        return false;
      }

      // Online status filter
      const isBlacklisted = Boolean(tape.blacklisted || tape.assignment?.blacklisted);
      const isOffline =
        tape.offline === true || tape.online === false || tape.assignment?.online === false;
      const isOnline =
        !isBlacklisted &&
        !isOffline &&
        (tape.online === true || tape.assignment?.online === true);

      if (onlineFilter === 'online' && !isOnline) {
        return false;
      }
      if (onlineFilter === 'offline' && !isOffline) {
        return false;
      }
      if (onlineFilter === 'blacklisted' && !isBlacklisted) {
        return false;
      }

      // Location filter
      if (locationFilter !== 'all' && locKind !== locationFilter) {
        return false;
      }

      // Barcode / pool keyword search
      if (keyword) {
        const libSerial = getTapeLibrarySerial(tape, selectedLibrarySerial);
        const hay = `${tape.barcode} ${poolName} ${poolId ?? ''} ${libSerial}`.toLowerCase();
        if (!hay.includes(keyword)) {
          return false;
        }
      }
      return true;
    });
  }, [
    tapes,
    searchText,
    selectedLogicalLibrary,
    selectedPool,
    logicalLibraries,
    allowedPoolIdsForActiveLL,
    presenceFilter,
    purposeFilter,
    pooledFilter,
    onlineFilter,
    locationFilter,
    selectedLibrarySerial,
  ]);

  const hasClientFilterActive =
    Boolean(searchText.trim()) ||
    presenceFilter !== 'all' ||
    purposeFilter !== 'all' ||
    pooledFilter !== 'all' ||
    onlineFilter !== 'all' ||
    locationFilter !== 'all';

  const columns: ColumnsType<EnrichedTape> = useMemo(
    () => [
      {
        title: '条码',
        dataIndex: 'barcode',
        key: 'barcode',
        width: 140,
        render: (barcode: string, record) => (
          <Button
            type="link"
            style={{ padding: 0, height: 'auto' }}
            onClick={() => setDetailTape(record)}
          >
            <MonoText>{barcode}</MonoText>
          </Button>
        ),
      },
      {
        title: '物理库',
        key: 'library',
        width: 150,
        render: (_, record) => {
          const serial = getTapeLibrarySerial(record, selectedLibrarySerial);
          return <span>{getLibraryDisplay(serial)}</span>;
        },
      },
      {
        title: '磁带池',
        key: 'pool',
        width: 180,
        render: (_, record) => {
          const poolId = resolveTapePoolId(record);
          const poolName = resolveTapePoolName(record);
          const llName = resolveTapeLogicalLibraryName(record);
          const llId = resolveTapeLogicalLibraryId(record);
          if(record.media_group)return <Space direction="vertical" size={0}><span>{record.storage_pool||'未加入存储池'}</span><span>{record.media_group}</span></Space>;
          if (!poolId) {
            return (
              <Space direction="vertical" size={2}>
                <Tag style={{ marginInlineEnd: 0 }}>未分池</Tag>
                {(llName || llId) && (
                  <Typography.Text type="secondary" style={{ fontSize: 11 }}>
                    逻辑库：{llName ?? llId}
                  </Typography.Text>
                )}
              </Space>
            );
          }
          return (
            <Space direction="vertical" size={0}>
              <span>{poolName ?? '—'}</span>
              <Typography.Text type="secondary" style={{ fontSize: 11 }}>
                <MonoText>{poolId.slice(0, 8)}…</MonoText>
                {(llName || llId) && ` · ${llName ?? llId}`}
              </Typography.Text>
            </Space>
          );
        },
      },
      {
        title: '用途',
        key: 'purpose',
        width: 90,
        render: (_, record) => {
          const purpose = resolveTapePurpose(record);
          return purpose === 'cleaning' ? (
            <Tag color="purple">清洗带</Tag>
          ) : (
            <Tag color="blue">数据带</Tag>
          );
        },
      },
      {
        title: '库存状态',
        key: 'presence',
        width: 120,
        render: (_, record) => {
          const meta = getTapePresenceMeta(record);
          const isPooledNotObserved =
            Boolean(resolveTapePoolId(record)) && resolveTapePresence(record) === 'not_observed';
          return (
            <Space direction="vertical" size={0}>
              <StatusPill tone={meta.tone}>{meta.label}</StatusPill>
              {isPooledNotObserved && (
                <Typography.Text type="secondary" style={{ fontSize: 11 }}>
                  保留原归属
                </Typography.Text>
              )}
            </Space>
          );
        },
      },
      {
        title: '当前位置',
        key: 'location',
        width: 150,
        render: (_, record) => {
          const inIe = isTapeInSharedIe(record);
          const serial = getTapeLibrarySerial(record, selectedLibrarySerial);
          return (
            <Space size={4} wrap>
              <span>{formatTapeLocation(record)}</span>
              {inIe && serial && (
                <Button
                  type="link"
                  size="small"
                  style={{ padding: 0, height: 'auto', fontSize: 12 }}
                  onClick={() => openSharedIeDrawer(serial)}
                >
                  共享区
                </Button>
              )}
            </Space>
          );
        },
      },
      {
        title: '在线状态',
        key: 'online',
        width: 100,
        render: (_, record) => {
          if (resolveTapePurpose(record) === 'cleaning') {
            return <Typography.Text type="secondary">—</Typography.Text>;
          }
          const meta = getTapeOnlineMeta(record);
          return <StatusPill tone={meta.tone}>{meta.label}</StatusPill>;
        },
      },
      {
        title: `剩余容量（${unit === 'binary' ? 'GiB/TiB' : 'GB/TB'}）`,
        key: 'available',
        width: 150,
        render: (_, record) => {
          if (resolveTapePurpose(record) === 'cleaning') {
            return <Typography.Text type="secondary">—</Typography.Text>;
          }
          return <MonoText>{formatCapacityDisplay(record.available, unit)}</MonoText>;
        },
      },
      {
        title: '操作',
        key: 'actions',
        width: 310,
        render: (_, record) => {
          const isCleaning = resolveTapePurpose(record) === 'cleaning';
          const isPooled = Boolean(resolveTapePoolId(record));
          const inSharedIe = isTapeInSharedIe(record);
          const ownedByOtherLL = isTapeOwnedByOtherLogicalLibrary(
            record,
            selectedLogicalLibrary || null,
            allowedPoolIdsForActiveLL,
          );

          if (isCleaning) {
            return (
              <Space size={6} wrap>
                <Button size="small" onClick={() => setDetailTape(record)}>
                  详情
                </Button>
                <Tooltip title="清洗带仅用于驱动器清洁，不支持数据带操作">
                  <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                    清洗带（无数据带操作）
                  </Typography.Text>
                </Tooltip>
              </Space>
            );
          }

          if (ownedByOtherLL) {
            const ownerLabel =
              resolveTapeLogicalLibraryName(record) ??
              resolveTapeLogicalLibraryId(record) ??
              '其他逻辑库';
            return (
              <Space size={6} wrap>
                <Button size="small" onClick={() => setDetailTape(record)}>
                  详情
                </Button>
                <Tooltip title={`该磁带归属「${ownerLabel}」，当前逻辑库视图不可移动或纳管`}>
                  <Tag color="default" style={{ marginInlineEnd: 0 }}>
                    归属 {ownerLabel}
                  </Tag>
                </Tooltip>
              </Space>
            );
          }

          const poolOptionsUnavailable = !isAllLibraries &&
            poolScopeReady !== JSON.stringify([selectedLibrarySerial, namespace, selectedLogicalLibrary]);
          const moreItems: MenuProps['items'] = isPooled
            ? [
                {
                  key: 'import',
                  disabled: poolOptionsUnavailable,
                  label: '导入已有数据',
                  onClick: () => void handleTriggerAction('import', record),
                },
                {
                  key: 'assign',
                  disabled: poolOptionsUnavailable,
                  label: '初始化并分配',
                  onClick: () => void handleTriggerAction('assign', record),
                },
                {
                  key: 'online',
                  label: '上线',
                  onClick: () => void handleTriggerAction('online', record),
                },
                {
                  key: 'offline',
                  label: '下线',
                  onClick: () => void handleTriggerAction('offline', record),
                },
                {
                  key: 'set',
                  label: '黑名单设置',
                  onClick: () => void handleTriggerAction('set', record),
                },
                {
                  key: 'validate',
                  label: '校验磁带',
                  onClick: () => void handleTriggerAction('validate', record),
                },
                { type: 'divider' },
                {
                  key: 'unassign',
                  label: '取消分配',
                  onClick: () => void handleTriggerAction('unassign', record),
                },
                {
                  key: 'reclaim',
                  label: '空间回收',
                  danger: true,
                  onClick: () => void handleTriggerAction('reclaim', record),
                },
              ]
            : [
                {
                  key: inSharedIe ? 'move_home' : 'move_ie',
                  label: inSharedIe ? '移回归位槽' : '移至运维槽位',
                  onClick: () =>
                    void handleTriggerAction(inSharedIe ? 'move_home' : 'move_ie', record),
                },
              ];

          return (
            <Space size={4} wrap>
              <Button size="small" onClick={() => setDetailTape(record)}>
                详情
              </Button>
              {!isPooled ? (
                <>
                  <Button
                    size="small"
                    type="primary"
                    disabled={isReadOnly || poolOptionsUnavailable}
                    onClick={() => void handleTriggerAction('assign', record)}
                  >
                    初始化并分配
                  </Button>
                  <Button
                    size="small"
                    disabled={isReadOnly || poolOptionsUnavailable}
                    onClick={() => void handleTriggerAction('import', record)}
                  >
                    导入已有数据
                  </Button>
                  <Dropdown menu={{ items: moreItems }} trigger={['click']} disabled={isReadOnly}>
                    <Button size="small" disabled={isReadOnly}>
                      更多 <DownOutlined />
                    </Button>
                  </Dropdown>
                </>
              ) : (
                <>
                  <Button
                    size="small"
                    disabled={isReadOnly}
                    onClick={() =>
                      void handleTriggerAction(inSharedIe ? 'move_home' : 'move_ie', record)
                    }
                  >
                    {inSharedIe ? '移回归位槽' : '移至运维槽位'}
                  </Button>
                  <Dropdown menu={{ items: moreItems }} trigger={['click']} disabled={isReadOnly}>
                    <Button size="small" disabled={isReadOnly}>
                      更多 <DownOutlined />
                    </Button>
                  </Dropdown>
                </>
              )}
            </Space>
          );
        },
      },
    ],
    [
      unit,
      isReadOnly,
      isAllLibraries,
      poolScopeReady,
      namespace,
      selectedLibrarySerial,
      selectedLogicalLibrary,
      allowedPoolIdsForActiveLL,
      getLibraryDisplay,
      openSharedIeDrawer,
      handleTriggerAction,
    ],
  );

  const closeTapeAction = () => {
    actionScopeRef.current++;
    actionAbortRef.current?.abort();
    setActiveAction(null);
  };
  const clearTapeScope = () => {
    fetchSeqRef.current++;
    setTapes([]);
    setNextCursor(null);
    setDetailTape(null);
    closeTapeAction();
    setActionError(null);
  };
  const handlePoolFilterChange = (val: string) => {
    if (val === selectedPool) return;
    clearTapeScope();
    setSelectedPool(val);
    setCursorStack([undefined]);
  };

  const handleLogicalLibraryChange = (val: string) => {
    if (val === selectedLogicalLibrary) return;
    clearTapeScope();
    poolSeqRef.current++;
    setPools([]);
    setPoolScopeReady(null);
    setSelectedLogicalLibrary(val);
    setSelectedPool('');
    setCursorStack([undefined]);
  };

  const handleNextPage = () => {
    if (nextCursor) {
      clearTapeScope();
      setCursorStack((prev) => [...prev, nextCursor]);
    }
  };

  const handlePrevPage = () => {
    clearTapeScope();
    setCursorStack((prev) => prev.slice(0, -1));
  };

  const detailSerial = detailTape ? getTapeLibrarySerial(detailTape, selectedLibrarySerial) : null;
  const detailNamespace =
    detailSerial && detailSerial === selectedLibrarySerial
      ? namespace
      : detailSerial
        ? (contextsByLibrary[detailSerial]?.namespace ?? detailTape?.namespace ?? null)
        : null;
  useEffect(() => {
    if (detailSerial && !detailNamespace) {
      void getContextForLibrary(detailSerial);
    }
  }, [detailSerial, detailNamespace, getContextForLibrary]);
  const detailScopeChanged = Boolean(detailTape?.namespace && detailNamespace &&
    detailTape.namespace !== detailNamespace);
  useEffect(() => {
    if (detailScopeChanged) {
      setDetailTape(null);
      setActionError('带库目录已切换，请刷新后重新选择磁带');
    }
  }, [detailScopeChanged]);
  const detailOwnedByOtherLL = detailTape
    ? isTapeOwnedByOtherLogicalLibrary(
        detailTape,
        selectedLogicalLibrary || null,
        allowedPoolIdsForActiveLL,
      )
    : false;

  return (
    <Space direction="vertical" size={16} style={{ width: '100%' }}>
      {msgContextHolder}

      <PageHeaderBar
        title="磁带"
        breadcrumbs={[{ title: '介质管理' }, { title: '磁带' }]}
        subtitle="查看每盘磁带的位置、用途、分池归属与剩余容量，并执行生命周期维护操作"
        inventoryCollectedAt={
          activeLibrary?.inventory_collected_at ??
          activeLibrary?.inventory_observation?.observed_at ??
          null
        }
        inventoryState={activeLibrary?.inventory_state ?? null}
        pageRefreshedAt={pageRefreshedAt}
        refreshing={loading}
        onRefresh={() => void fetchTapes()}
        extra={
          <Segmented
            value={unit}
            onChange={(val) => setUnit(val as CapacityUnit)}
            options={[
              { label: '十进制 (GB/TB)', value: 'decimal' },
              { label: '二进制 (GiB/TiB)', value: 'binary' },
            ]}
          />
        }
      />

      {partialFailureInfo && (
        <Alert
          type="warning"
          showIcon
          message={`已获取 ${partialFailureInfo.loadedCount}/${partialFailureInfo.totalCount} 座带库，统计仅含已加载的带库`}
          description={`加载失败的物理带库：${partialFailureInfo.failedSerials.map((s) => getLibraryDisplay(s)).join('、')}。`}
          action={
            <Button size="small" onClick={() => void fetchTapes()}>
              重新加载
            </Button>
          }
        />
      )}

      <Card style={{ borderColor: '#e0e7ef', borderRadius: 6 }}>
        <Space direction="vertical" size={14} style={{ width: '100%' }}>
          {/* 8 Filters toolbar */}
          <Space wrap size={10} style={{ width: '100%' }}>
            <Select
              aria-label="按物理带库筛选"
              style={{ minWidth: 160 }}
              value={selectedLibrary ?? ALL_LIBRARIES}
              onChange={(val) => selectLibrary(val)}
              options={[
                { value: ALL_LIBRARIES, label: '全部物理带库' },
                ...libraries.map((lib) => ({
                  value: lib.library_serial,
                  label: getLibraryDisplay(lib.library_serial),
                })),
              ]}
            />
            <Select
              aria-label="按逻辑带库筛选"
              style={{ minWidth: 150 }}
              value={selectedLogicalLibrary}
              disabled={isAllLibraries}
              onChange={handleLogicalLibraryChange}
              options={[
                { value: '', label: '全部逻辑带库' },
                ...logicalLibraries.map((ll) => ({ value: ll.id, label: ll.name })),
              ]}
            />
            <Select
              aria-label="按普通磁带池筛选"
              style={{ minWidth: 150 }}
              value={selectedPool}
              disabled={isAllLibraries}
              onChange={handlePoolFilterChange}
              options={[
                { value: '', label: '全部普通池' },
                ...pools.map((p) => ({ value: p.id, label: p.name })),
              ]}
            />
            <Select
              aria-label="按用途筛选"
              style={{ minWidth: 120 }}
              value={purposeFilter}
              onChange={(val) => setPurposeFilter(val as PurposeFilterValue)}
              options={[
                { value: 'all', label: '全部用途' },
                { value: 'data', label: '数据带' },
                { value: 'cleaning', label: '清洗带' },
              ]}
            />
            <Select
              aria-label="按是否分池筛选"
              style={{ minWidth: 130 }}
              value={pooledFilter}
              onChange={(val) => setPooledFilter(val as PooledFilterValue)}
              options={[
                { value: 'all', label: '全部分池状态' },
                { value: 'pooled', label: '已分池' },
                { value: 'unpooled', label: '未分池' },
              ]}
            />
            <Select
              aria-label="按在线状态筛选"
              style={{ minWidth: 130 }}
              value={onlineFilter}
              onChange={(val) => setOnlineFilter(val as OnlineFilterValue)}
              options={[
                { value: 'all', label: '全部在线状态' },
                { value: 'online', label: '在线' },
                { value: 'offline', label: '离线' },
                { value: 'blacklisted', label: '已拉黑' },
              ]}
            />
            <Select
              aria-label="按库存状态筛选"
              style={{ minWidth: 130 }}
              value={presenceFilter}
              onChange={setPresenceFilter}
              options={[
                { value: 'all', label: '全部库存状态' },
                { value: 'observed', label: '已发现' },
                { value: 'not_observed', label: '本次未发现' },
                { value: 'unknown', label: '库存未知' },
              ]}
            />
            <Select
              aria-label="按位置筛选"
              style={{ minWidth: 130 }}
              value={locationFilter}
              onChange={(val) => setLocationFilter(val as LocationFilterValue)}
              options={[
                { value: 'all', label: '全部位置' },
                { value: 'homeslot', label: '存储槽' },
                { value: 'drive', label: '驱动器' },
                { value: 'ieslot', label: '运维槽位' },
                { value: 'unknown', label: '位置未知' },
              ]}
            />
            <Space size={6} align="center">
              <Input
                allowClear
                aria-label="按条码搜索"
                style={{ width: 200 }}
                value={searchText}
                onChange={(e) => setSearchText(e.target.value)}
                placeholder="搜索条码或磁带池..."
              />
              {(hasClientFilterActive || nextCursor || tapes.length > 0) && (
                <Tag color="default" style={{ marginInlineEnd: 0 }}>
                  仅筛选已加载结果
                </Tag>
              )}
            </Space>
          </Space>

          {listError && (
            <Alert
              type="error"
              showIcon
              message="加载磁带库存失败"
              description={listError}
              closable
              onClose={() => setListError(null)}
            />
          )}

          {actionError && (
            <Alert
              type="error"
              showIcon
              message="磁带操作未能提交"
              description={actionError}
              closable
              onClose={() => setActionError(null)}
            />
          )}

          <Table<EnrichedTape>
            rowKey={(record) => getTapeRowKey(record, selectedLibrarySerial)}
            columns={columns}
            dataSource={filteredTapes}
            loading={loading || contextLoading}
            pagination={false}
            size="middle"
            scroll={{ x: 1260 }}
            locale={{
              emptyText: loading ? '正在加载磁带库存…' : '当前筛选条件下无磁带记录',
            }}
          />

          <div
            style={{
              display: 'flex',
              justifyContent: 'space-between',
              alignItems: 'center',
              paddingTop: 4,
            }}
          >
            <Typography.Text type="secondary">
              当前已加载 {tapes.length} 盘，筛选后显示 {filteredTapes.length} 盘
              {isAllLibraries ? '（跨库汇总）' : ''}（第 {cursorStack.length} 页）
            </Typography.Text>
            <Space>
                <Button disabled={cursorStack.length <= 1 || loading} onClick={handlePrevPage}>
                  上一页
                </Button>
                <Button disabled={!nextCursor || loading} onClick={handleNextPage}>
                  下一页
                </Button>
            </Space>
          </div>
        </Space>
      </Card>

      <TapeDetailDrawer
        open={Boolean(detailTape) && !detailScopeChanged}
        tape={detailTape}
        librarySerial={detailSerial}
        libraryDisplayName={getLibraryDisplay(detailSerial)}
        namespace={detailNamespace}
        logicalLibrary={selectedLogicalLibrary || undefined}
        ownedByOtherLogicalLibrary={detailOwnedByOtherLL}
        unit={unit}
        isReadOnly={isReadOnly}
        onClose={() => setDetailTape(null)}
        onOpenSharedIe={(serial) => openSharedIeDrawer(serial)}
        onTriggerAction={(action, tape) => {
          setDetailTape(null);
          void handleTriggerAction(action, tape);
        }}
      />

      <TapeActionDrawers
        action={activeAction?.type ?? null}
        tape={activeAction?.tape ?? null}
        librarySerial={activeAction?.librarySerial ?? null}
        libraryDisplayName={getLibraryDisplay(activeAction?.librarySerial)}
        namespace={activeAction?.namespace ?? null}
        epoch={activeAction?.epoch ?? null}
        logicalLibrary={selectedLogicalLibrary || undefined}
        pools={activeAction?.pools ?? pools}
        submitting={submitting}
        onClose={closeTapeAction}
        onSubmitMutation={handleSubmitMutation}
      />
    </Space>
  );
};

export default TapesPage;
