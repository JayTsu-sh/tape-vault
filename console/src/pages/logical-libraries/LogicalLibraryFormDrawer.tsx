import React, { useEffect, useMemo, useRef, useState } from 'react';
import {
  Alert,
  Button,
  Card,
  Checkbox,
  Col,
  Descriptions,
  Divider,
  Drawer,
  Input,
  Row,
  Select,
  Space,
  Statistic,
  Steps,
  Tag,
  Typography,
  message,
} from 'antd';
import { MonoText } from '@/components/MonoText';
import { useLibraryContext } from '@/context/LibraryContext';
import { useTaskTracker } from '@/context/TaskTrackerContext';
import { ApiError, formatUserFacingError } from '@/services/http';
import {
  buildCreateLogicalLibraryAction,
  buildReplaceLogicalLibraryAction,
  listLogicalLibraries,
  resolveInventoryState,
} from '@/services/logicalLibrariesApi';
import type {
  CreateLogicalLibraryResponse,
  LogicalLibraryChangeReceipt,
  LogicalLibraryListResponse,
  LogicalLibraryRecord,
} from '@/services/logicalLibrariesApi';
import { generateOperationUuid } from '@/services/tasksApi';
import type { InventoryState, LibrarySummary } from '@/services/types';

export interface LogicalLibraryTargetContext {
  librarySerial: string;
  libraryName?: string;
  namespace: string;
  listData: LogicalLibraryListResponse | null;
  librarySummary?: LibrarySummary | null;
}

export interface LogicalLibraryFormDrawerProps {
  open: boolean;
  mode: 'create' | 'edit';
  /** Available physical library contexts (allows selecting target physical library when opened from ALL_LIBRARIES). */
  availableTargets: LogicalLibraryTargetContext[];
  /** Initial physical library serial; locked in edit mode or when a single physical library is selected. */
  initialLibrarySerial: string | null;
  editingRecord: LogicalLibraryRecord | null;
  onClose: () => void;
  onSuccess: (info?: { operation: string; logicalLibraryId: string; librarySerial: string }) => void;
}

function uniqueSortedStrings(list: string[]): string[] {
  return Array.from(new Set(list)).sort((a, b) => a.localeCompare(b));
}

function uniqueSortedNumbers(list: number[]): number[] {
  return Array.from(new Set(list)).sort((a, b) => a - b);
}

function validateLogicalLibraryName(value: string): string | null {
  if (!value) {
    return '请输入逻辑带库名称';
  }
  if (value !== value.trim()) {
    return '名称首尾不能包含空白字符';
  }
  if (value.includes('/')) {
    return '名称不能包含斜杠 /';
  }
  if (value === '.' || value === '..') {
    return '名称不能为 . 或 ..';
  }
  if (value.length > 255) {
    return '名称长度不能超过 255 个字符';
  }
  return null;
}

function isConflictError(err: unknown): boolean {
  return err instanceof ApiError && err.status === 409;
}

const CREATE_STEPS = [
  { title: '物理库与名称' },
  { title: '选择驱动器' },
  { title: '选择存储槽' },
  { title: '核对并提交' },
];

export const LogicalLibraryFormDrawer: React.FC<LogicalLibraryFormDrawerProps> = ({
  open,
  mode,
  availableTargets,
  initialLibrarySerial,
  editingRecord: initialRecord,
  onClose,
  onSuccess,
}) => {
  const { navigateWithScope } = useLibraryContext();
  const { submitManagedMutation } = useTaskTracker();

  const [editNamespace, setEditNamespace] = useState('');
  const [editingRecord, setEditingRecord] = useState(initialRecord);
  const [refreshed, setRefreshed] = useState<LogicalLibraryListResponse | null>(null);
  const wasOpenRef = useRef(false);

  const [step, setStep] = useState<number>(0);
  const [targetSerial, setTargetSerial] = useState<string>('');
  const [name, setName] = useState<string>('');
  const [nameError, setNameError] = useState<string | null>(null);
  const [selectedDrives, setSelectedDrives] = useState<string[]>([]);
  const [selectedStorageSlots, setSelectedStorageSlots] = useState<number[]>([]);
  const [fixedUuid, setFixedUuid] = useState<string>('');
  const [submitting, setSubmitting] = useState(false);
  const [submitError, setSubmitError] = useState<string | null>(null);
  const [conflictNotice, setConflictNotice] = useState<string | null>(null);

  // Initialize only when opening. A background refresh on conflict must preserve user input.
  useEffect(() => {
    const justOpened = open && !wasOpenRef.current;
    wasOpenRef.current = open;

    if (!open) {
      setSubmitting(false);
      return;
    }

    if (!justOpened) {
      return;
    }

    setEditingRecord(initialRecord);
    setRefreshed(null);
    setStep(0);
    setNameError(null);
    setSubmitError(null);
    setConflictNotice(null);
    setFixedUuid(generateOperationUuid());

    const resolvedSerial =
      (mode === 'edit' ? initialRecord?.library_serial : null) ||
      initialLibrarySerial ||
      availableTargets[0]?.librarySerial ||
      '';
    setTargetSerial(resolvedSerial);
    setEditNamespace(availableTargets.find((t) => t.librarySerial === resolvedSerial)?.namespace ?? '');

    if (mode === 'edit' && initialRecord) {
      setName(initialRecord.name);
      setSelectedDrives([...initialRecord.resources.drives]);
      setSelectedStorageSlots([...initialRecord.resources.storage_slots]);
    } else {
      setName('');
      setSelectedDrives([]);
      setSelectedStorageSlots([]);
    }
  }, [open, mode, initialRecord, initialLibrarySerial, availableTargets]);

  const activeTarget = useMemo(() => {
    return (
      availableTargets.find((t) => t.librarySerial === targetSerial) ?? availableTargets[0] ?? null
    );
  }, [availableTargets, targetSerial]);

  const effectiveSerial = activeTarget?.librarySerial ?? targetSerial;
  const effectiveNamespace = activeTarget?.namespace ?? '';
  const listData = refreshed ?? activeTarget?.listData ?? null;
  const latest = effectiveSerial === targetSerial && editNamespace === effectiveNamespace
    ? listData?.items.find((item) => item.id === editingRecord?.id)
    : undefined;
  const owned = mode === 'edit' ? (latest ?? editingRecord)?.resources : undefined;
  const unavailableDrives = refreshed ? selectedDrives.filter((drive) =>
    !owned?.drives.includes(drive) && !refreshed.unallocated_resources?.drives.includes(drive)) : [];
  const unavailableSlots = refreshed ? selectedStorageSlots.filter((slot) =>
    !owned?.storage_slots.includes(slot) && !refreshed.unallocated_resources?.storage_slots.includes(slot)) : [];
  const needsReview = mode === 'edit' && (!latest || latest.revision !== editingRecord?.revision);
  const nameConflict = editingRecord && latest && name !== editingRecord.name &&
    latest.name !== editingRecord.name && name !== latest.name;

  function mergeLatest(keepName: boolean) {
    if (!latest || !editingRecord || !editDiff) return;
    if (!keepName || name === editingRecord.name) setName(latest.name);
    setSelectedDrives(uniqueSortedStrings([
      ...latest.resources.drives.filter((d) => !editDiff.removedDrives.includes(d)),
      ...editDiff.addedDrives,
    ]));
    setSelectedStorageSlots(uniqueSortedNumbers([
      ...latest.resources.storage_slots.filter((s) => !editDiff.removedSlots.includes(s)),
      ...editDiff.addedSlots,
    ]));
    setEditingRecord(latest);
    setFixedUuid(generateOperationUuid());
    setConflictNotice(null);
    setSubmitError(null);
  }
  const librarySummary = activeTarget?.librarySummary ?? null;
  const unallocated = listData?.unallocated_resources ?? null;

  const inventoryState: InventoryState = useMemo(
    () => resolveInventoryState(listData, librarySummary),
    [listData, librarySummary],
  );
  const inventoryCurrent = inventoryState === 'current';
  const creationBlock = mode === 'create' && listData?.creation_blocked_reason;

  // Compute physical library resource totals, allocated, and unallocated (drives & storage slots ONLY)
  const driveStats = useMemo(() => {
    const allocatedSet = new Set<string>();
    for (const item of listData?.items ?? []) {
      for (const d of item.resources.drives) {
        allocatedSet.add(d);
      }
    }
    const ownedSet = new Set<string>(
      mode === 'edit' && editingRecord ? editingRecord.resources.drives : [],
    );
    const unallocatedList = uniqueSortedStrings(unallocated?.drives ?? []);
    const allKnown = uniqueSortedStrings([...Array.from(allocatedSet), ...unallocatedList]);
    const total =
      typeof librarySummary?.num_of_drives === 'number' && librarySummary.num_of_drives >= allKnown.length
        ? librarySummary.num_of_drives
        : allKnown.length;

    const eligibleSet = listData?.eligible_resources?.drives
      ? new Set(listData.eligible_resources.drives)
      : null;
    const ineligibleReasons = listData?.ineligible_reasons?.drives ?? {};

    const candidates = uniqueSortedStrings([...Array.from(ownedSet), ...unallocatedList]).map(
      (serial) => {
        const owned = ownedSet.has(serial);
        const reason = ineligibleReasons[serial];
        const eligible = owned || (eligibleSet ? eligibleSet.has(serial) : !reason);
        return {
          serial,
          owned,
          eligible,
          reason: reason ?? (eligible ? undefined : '暂不满足当前分配条件'),
        };
      },
    );

    return {
      total,
      allocated: allocatedSet.size,
      unallocated: unallocatedList.length,
      selected: selectedDrives.length,
      candidates,
    };
  }, [listData, unallocated, librarySummary, mode, editingRecord, selectedDrives]);

  const storageSlotStats = useMemo(() => {
    const allocatedSet = new Set<number>();
    for (const item of listData?.items ?? []) {
      for (const s of item.resources.storage_slots) {
        allocatedSet.add(s);
      }
    }
    const ownedSet = new Set<number>(
      mode === 'edit' && editingRecord ? editingRecord.resources.storage_slots : [],
    );
    const unallocatedList = uniqueSortedNumbers(unallocated?.storage_slots ?? []);
    const allKnown = uniqueSortedNumbers([...Array.from(allocatedSet), ...unallocatedList]);
    const total =
      typeof librarySummary?.num_of_slots === 'number' && librarySummary.num_of_slots >= allKnown.length
        ? librarySummary.num_of_slots
        : allKnown.length;

    const eligibleSet = listData?.eligible_resources?.storage_slots
      ? new Set(listData.eligible_resources.storage_slots)
      : null;
    const ineligibleReasons = listData?.ineligible_reasons?.storage_slots ?? {};

    const candidates = uniqueSortedNumbers([...Array.from(ownedSet), ...unallocatedList]).map(
      (slot) => {
        const owned = ownedSet.has(slot);
        const reason = ineligibleReasons[String(slot)];
        const eligible = owned || (eligibleSet ? eligibleSet.has(slot) : !reason);
        return {
          slot,
          owned,
          eligible,
          reason: reason ?? (eligible ? undefined : '暂不满足当前分配条件'),
        };
      },
    );

    return {
      total,
      allocated: allocatedSet.size,
      unallocated: unallocatedList.length,
      selected: selectedStorageSlots.length,
      candidates,
    };
  }, [listData, unallocated, librarySummary, mode, editingRecord, selectedStorageSlots]);

  // Edit diff preview (drives & storage slots ONLY — zero I/E!)
  const editDiff = useMemo(() => {
    if (mode !== 'edit' || !editingRecord) {
      return null;
    }
    const origDrives = new Set(editingRecord.resources.drives);
    const nextDrives = new Set(selectedDrives);
    const addedDrives = selectedDrives.filter((d) => !origDrives.has(d));
    const removedDrives = editingRecord.resources.drives.filter((d) => !nextDrives.has(d));

    const origSlots = new Set(editingRecord.resources.storage_slots);
    const nextSlots = new Set(selectedStorageSlots);
    const addedSlots = selectedStorageSlots.filter((s) => !origSlots.has(s));
    const removedSlots = editingRecord.resources.storage_slots.filter((s) => !nextSlots.has(s));

    const nameChanged = name !== editingRecord.name;
    const resourcesChanged =
      addedDrives.length > 0 ||
      removedDrives.length > 0 ||
      addedSlots.length > 0 ||
      removedSlots.length > 0;

    return {
      nameChanged,
      resourcesChanged,
      addedDrives: uniqueSortedStrings(addedDrives),
      removedDrives: uniqueSortedStrings(removedDrives),
      addedSlots: uniqueSortedNumbers(addedSlots),
      removedSlots: uniqueSortedNumbers(removedSlots),
    };
  }, [mode, editingRecord, name, selectedDrives, selectedStorageSlots]);

  const handleTargetLibraryChange = (nextSerial: string) => {
    setTargetSerial(nextSerial);
    setRefreshed(null);
    setSelectedDrives([]);
    setSelectedStorageSlots([]);
    setSubmitError(null);
    setConflictNotice(null);
  };

  const handleToggleDrive = (serial: string, checked: boolean) => {
    setSelectedDrives((prev) => {
      if (checked) {
        return uniqueSortedStrings([...prev, serial]);
      }
      return prev.filter((item) => item !== serial);
    });
  };

  const handleToggleSlot = (slot: number, checked: boolean) => {
    setSelectedStorageSlots((prev) => {
      if (checked) {
        return uniqueSortedNumbers([...prev, slot]);
      }
      return prev.filter((item) => item !== slot);
    });
  };

  const handleNextStep = () => {
    setSubmitError(null);
    if (step === 0) {
      if (!effectiveSerial) {
        setSubmitError('请选择所属物理带库');
        return;
      }
      const err = validateLogicalLibraryName(name);
      if (err) {
        setNameError(err);
        return;
      }
      setNameError(null);
    }
    setStep((prev) => Math.min(prev + 1, CREATE_STEPS.length - 1));
  };

  const handlePrevStep = () => {
    setSubmitError(null);
    setStep((prev) => Math.max(prev - 1, 0));
  };

  const handleSubmit = async () => {
    if (creationBlock || needsReview) return;
    const err = validateLogicalLibraryName(name);
    if (err) {
      setNameError(err);
      if (mode === 'create') {
        setStep(0);
      }
      return;
    }
    setNameError(null);

    if (!effectiveSerial || !effectiveNamespace) {
      setSubmitError('所属物理带库上下文未就绪，请稍后重试');
      return;
    }

    if (unavailableDrives.length || unavailableSlots.length) {
      setSubmitError('原选择中有资源已被占用，请返回上一步重新选择');
      setStep(1);
      return;
    }

    if (selectedDrives.length === 0 && selectedStorageSlots.length === 0) {
      setSubmitError('请至少选择 1 个驱动器或存储槽');
      return;
    }

    if (!inventoryCurrent && (mode === 'create' || editDiff?.resourcesChanged)) {
      setSubmitError('库存已过期，暂时无法调整资源');
      return;
    }

    setSubmitting(true);
    setSubmitError(null);
    setConflictNotice(null);

    try {
      if (mode === 'create') {
        const action = buildCreateLogicalLibraryAction(effectiveSerial, effectiveNamespace, {
          id: fixedUuid,
          name,
          resources: {
            drives: selectedDrives,
            storage_slots: selectedStorageSlots,
            ie_slots: [],
          },
        });
        const outcome = await submitManagedMutation<CreateLogicalLibraryResponse>(action);
        if (outcome.outcome === 'confirmed') {
          message.success(`逻辑带库「${name}」已创建`);
          onSuccess({
            operation: fixedUuid,
            logicalLibraryId: outcome.data.logical_library.id,
            librarySerial: effectiveSerial,
          });
          onClose();
        } else {
          onClose();
        }
      } else if (editingRecord) {
        const action = buildReplaceLogicalLibraryAction(
          effectiveSerial,
          effectiveNamespace,
          editingRecord.id,
          {
            revision: editingRecord.revision,
            operation: fixedUuid,
            replacement: {
              name,
              resources: {
                drives: selectedDrives,
                storage_slots: selectedStorageSlots,
                ie_slots: editingRecord.resources.ie_slots ?? [],
              },
            },
          },
        );
        const outcome = await submitManagedMutation<LogicalLibraryChangeReceipt>(action);
        if (outcome.outcome === 'confirmed') {
          message.success(`逻辑带库「${name}」已更新`);
          onSuccess({
            operation: fixedUuid,
            logicalLibraryId: editingRecord.id,
            librarySerial: effectiveSerial,
          });
          onClose();
        } else {
          onClose();
        }
      }
    } catch (err) {
      if (isConflictError(err)) {
        // AC05: preserve user's current selections, surface conflict notice, and refresh candidate state
        const detail = formatUserFacingError(err);
        setConflictNotice(
          detail && detail !== '资源状态冲突，请刷新后重新核对'
            ? `资源占用情况已更新，请重新核对所选资源（${detail}）`
            : '资源占用情况已更新，请重新核对所选资源',
        );
        setFixedUuid(generateOperationUuid());
        try {
          const fresh = await listLogicalLibraries(effectiveSerial, effectiveNamespace);
          if (fresh.library_serial !== effectiveSerial || fresh.namespace !== effectiveNamespace)
            throw Error('带库范围已变化，请关闭后重新打开');
          setRefreshed(fresh);
        } catch (error) {
          setSubmitError(formatUserFacingError(error));
        }
      } else {
        setSubmitError(formatUserFacingError(err));
      }
    } finally {
      setSubmitting(false);
    }
  };

  const renderInventoryStaleBanner = () => {
    if (inventoryCurrent) {
      return null;
    }
    return (
      <Alert
        type="warning"
        showIcon
        message="库存已过期，暂时无法调整资源"
        description={
          <Space direction="vertical" size={6}>
            <span>
              {inventoryState === 'uncollected'
                ? '当前物理带库尚未采集完整库存，暂时无法调整驱动器或存储槽分配。'
                : '当前物理带库库存已过期，请先查看物理带库盘点结果后再调整资源。'}
            </span>
            <Button
              type="link"
              size="small"
              style={{ padding: 0, height: 'auto' }}
              onClick={() => {
                navigateWithScope('/libraries', { librarySerial: effectiveSerial });
              }}
            >
              查看盘点结果
            </Button>
          </Space>
        }
      />
    );
  };

  const renderDriveSelector = () => {
    const resourceControlsDisabled = submitting || !inventoryCurrent;
    return (
      <Space direction="vertical" size={12} style={{ width: '100%' }}>
        <Row gutter={12}>
          <Col span={6}>
            <Card size="small">
              <Statistic title="总量" value={driveStats.total} />
            </Card>
          </Col>
          <Col span={6}>
            <Card size="small">
              <Statistic title="已分配" value={driveStats.allocated} />
            </Card>
          </Col>
          <Col span={6}>
            <Card size="small">
              <Statistic title="未分配" value={driveStats.unallocated} />
            </Card>
          </Col>
          <Col span={6}>
            <Card size="small">
              <Statistic title="本次选择" value={driveStats.selected} />
            </Card>
          </Col>
        </Row>

        <Typography.Text type="secondary" style={{ fontSize: 12 }}>
          仅展示当前物理带库（{effectiveSerial || '—'}）的候选驱动器，区分「未分配」与「满足当前分配条件」。
        </Typography.Text>

        {driveStats.candidates.length === 0 ? (
          <Alert type="info" showIcon message="当前物理带库暂无可选驱动器" />
        ) : (
          <Space direction="vertical" size={8} style={{ width: '100%' }}>
            {driveStats.candidates.map((cand) => {
              const checked = selectedDrives.includes(cand.serial);
              const disabled = resourceControlsDisabled || (!cand.eligible && !checked);
              return (
                <div
                  key={cand.serial}
                  style={{
                    display: 'flex',
                    alignItems: 'center',
                    justifyContent: 'space-between',
                    padding: '8px 12px',
                    border: '1px solid #e0e7ef',
                    borderRadius: 6,
                    background: checked ? '#f0f5ff' : '#fff',
                  }}
                >
                  <Checkbox
                    checked={checked}
                    disabled={disabled}
                    onChange={(e) => handleToggleDrive(cand.serial, e.target.checked)}
                  >
                    <MonoText>{cand.serial}</MonoText>
                  </Checkbox>
                  <Space size={4} wrap>
                    {cand.owned ? (
                      <Tag color="blue">当前已分配</Tag>
                    ) : (
                      <Tag>未分配</Tag>
                    )}
                    {cand.eligible ? (
                      <Tag color="green">满足当前分配条件</Tag>
                    ) : (
                      <Tag color="warning">{cand.reason ?? '暂不满足当前分配条件'}</Tag>
                    )}
                  </Space>
                </div>
              );
            })}
          </Space>
        )}
      </Space>
    );
  };

  const renderStorageSlotSelector = () => {
    const resourceControlsDisabled = submitting || !inventoryCurrent;
    return (
      <Space direction="vertical" size={12} style={{ width: '100%' }}>
        <Row gutter={12}>
          <Col span={6}>
            <Card size="small">
              <Statistic title="总量" value={storageSlotStats.total} />
            </Card>
          </Col>
          <Col span={6}>
            <Card size="small">
              <Statistic title="已分配" value={storageSlotStats.allocated} />
            </Card>
          </Col>
          <Col span={6}>
            <Card size="small">
              <Statistic title="未分配" value={storageSlotStats.unallocated} />
            </Card>
          </Col>
          <Col span={6}>
            <Card size="small">
              <Statistic title="本次选择" value={storageSlotStats.selected} />
            </Card>
          </Col>
        </Row>

        <Typography.Text type="secondary" style={{ fontSize: 12 }}>
          仅展示当前物理带库（{effectiveSerial || '—'}）的候选存储槽，区分「未分配」与「满足当前分配条件」。
        </Typography.Text>

        {storageSlotStats.candidates.length === 0 ? (
          <Alert type="info" showIcon message="当前物理带库暂无可选存储槽" />
        ) : (
          <Space direction="vertical" size={8} style={{ width: '100%' }}>
            {storageSlotStats.candidates.map((cand) => {
              const checked = selectedStorageSlots.includes(cand.slot);
              const disabled = resourceControlsDisabled || (!cand.eligible && !checked);
              return (
                <div
                  key={cand.slot}
                  style={{
                    display: 'flex',
                    alignItems: 'center',
                    justifyContent: 'space-between',
                    padding: '8px 12px',
                    border: '1px solid #e0e7ef',
                    borderRadius: 6,
                    background: checked ? '#f0f5ff' : '#fff',
                  }}
                >
                  <Checkbox
                    checked={checked}
                    disabled={disabled}
                    onChange={(e) => handleToggleSlot(cand.slot, e.target.checked)}
                  >
                    <span>
                      存储槽 <MonoText>{String(cand.slot)}</MonoText>
                    </span>
                  </Checkbox>
                  <Space size={4} wrap>
                    {cand.owned ? (
                      <Tag color="blue">当前已分配</Tag>
                    ) : (
                      <Tag>未分配</Tag>
                    )}
                    {cand.eligible ? (
                      <Tag color="green">满足当前分配条件</Tag>
                    ) : (
                      <Tag color="warning">{cand.reason ?? '暂不满足当前分配条件'}</Tag>
                    )}
                  </Space>
                </div>
              );
            })}
          </Space>
        )}
      </Space>
    );
  };

  const renderCreateFooter = () => (
    <div style={{ display: 'flex', justifyContent: 'space-between', gap: 8 }}>
      <Button onClick={onClose} disabled={submitting}>
        取消
      </Button>
      <Space>
        {step > 0 && (
          <Button onClick={handlePrevStep} disabled={submitting}>
            上一步
          </Button>
        )}
        {step < CREATE_STEPS.length - 1 ? (
          <Button type="primary" onClick={handleNextStep} disabled={submitting || !!creationBlock}>
            下一步
          </Button>
        ) : (
          <Button
            type="primary"
            loading={submitting}
            disabled={!inventoryCurrent || !!creationBlock}
            onClick={() => {
              void handleSubmit();
            }}
          >
            提交创建
          </Button>
        )}
      </Space>
    </div>
  );

  const renderEditFooter = () => (
    <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8 }}>
      <Button onClick={onClose} disabled={submitting}>
        取消
      </Button>
      <Button
        type="primary"
        loading={submitting}
        disabled={needsReview || (!inventoryCurrent && Boolean(editDiff?.resourcesChanged))}
        onClick={() => {
          void handleSubmit();
        }}
      >
        保存变更
      </Button>
    </div>
  );

  const targetDisplayName = activeTarget?.libraryName
    ? activeTarget.libraryName !== effectiveSerial
      ? `${activeTarget.libraryName} (${effectiveSerial})`
      : effectiveSerial
    : effectiveSerial || '—';

  return (
    <Drawer
      title={mode === 'create' ? '新建逻辑带库' : '编辑逻辑带库'}
      width={640}
      open={open}
      onClose={onClose}
      destroyOnHidden
      maskClosable={!submitting}
      footer={mode === 'create' ? renderCreateFooter() : renderEditFooter()}
    >
      <Space direction="vertical" size={16} style={{ width: '100%' }}>
        {conflictNotice && (
          <Alert
            type="warning"
            showIcon
            message="资源占用情况已更新，请重新核对所选资源"
            description={conflictNotice}
          />
        )}

        {(unavailableDrives.length > 0 || unavailableSlots.length > 0) && (
          <Alert type="warning" showIcon message="所选资源已不可分配"
            description={[...unavailableDrives, ...unavailableSlots.map((slot) => `存储槽 ${slot}`)].join('、')}
            action={<Button onClick={() => {
              setSelectedDrives((prev) => prev.filter((drive) => !unavailableDrives.includes(drive)));
              setSelectedStorageSlots((prev) => prev.filter((slot) => !unavailableSlots.includes(slot)));
              setStep(1);
            }}>移除不可用选择</Button>}
          />
        )}

        {needsReview && (
          <Alert type="warning" showIcon
            message={latest ? `当前版本 ${latest.revision} · ${latest.name}` : '原逻辑带库已不可用，请关闭并刷新'}
            description={latest && (
              <Space direction="vertical">
                <span>最新驱动器 {latest.resources.drives.join('、') || '无'}，存储槽 {latest.resources.storage_slots.join('、') || '无'}。合并后请复核差异再保存。</span>
                <Button disabled={submitting} onClick={() => mergeLatest(true)}>
                  {nameConflict ? '合并并保留我的名称' : '合并最新版本并核对'}
                </Button>
                {nameConflict && <Button disabled={submitting} onClick={() => mergeLatest(false)}>合并并采用最新名称</Button>}
              </Space>
            )}
          />
        )}

        {submitError && (
          <Alert
            type="error"
            showIcon
            message={mode === 'create' ? '创建逻辑带库失败' : '更新逻辑带库失败'}
            description={submitError}
          />
        )}

        {renderInventoryStaleBanner()}

        {mode === 'create' ? (
          <>
            <Steps current={step} size="small" items={CREATE_STEPS} />

            {step === 0 && (
              <Space direction="vertical" size={14} style={{ width: '100%' }}>
                <div>
                  <label
                    htmlFor="ll-form-library-select"
                    style={{ display: 'block', marginBottom: 6, fontWeight: 500 }}
                  >
                    所属物理带库
                  </label>
                  <Select
                    id="ll-form-library-select"
                    aria-label="所属物理带库"
                    style={{ width: '100%' }}
                    value={effectiveSerial || undefined}
                    disabled={submitting || Boolean(initialLibrarySerial)}
                    placeholder="请选择要划分的物理带库"
                    onChange={handleTargetLibraryChange}
                    options={availableTargets.map((t) => ({
                      value: t.librarySerial,
                      label:
                        t.libraryName && t.libraryName !== t.librarySerial
                          ? `${t.libraryName} (${t.librarySerial})`
                          : t.librarySerial,
                    }))}
                  />
                </div>

                <div>
                  {creationBlock && <Alert type="warning" message={creationBlock} />}
                  <label
                    htmlFor="ll-form-name-input"
                    style={{ display: 'block', marginBottom: 6, fontWeight: 500 }}
                  >
                    逻辑带库名称
                  </label>
                  <Input
                    id="ll-form-name-input"
                    aria-label="逻辑带库名称"
                    value={name}
                    onChange={(e) => {
                      setName(e.target.value);
                      if (nameError) {
                        setNameError(null);
                      }
                    }}
                    placeholder="例如：A1"
                    maxLength={255}
                    disabled={submitting}
                    status={nameError ? 'error' : undefined}
                  />
                  {nameError && (
                    <Typography.Text type="danger" style={{ fontSize: 12, marginTop: 4, display: 'block' }}>
                      {nameError}
                    </Typography.Text>
                  )}
                </div>
              </Space>
            )}

            {step === 1 && renderDriveSelector()}

            {step === 2 && renderStorageSlotSelector()}

            {step === 3 && (
              <Space direction="vertical" size={14} style={{ width: '100%' }}>
                <Descriptions bordered size="small" column={1} title="核对创建信息">
                  <Descriptions.Item label="所属物理带库">{targetDisplayName}</Descriptions.Item>
                  <Descriptions.Item label="逻辑带库名称">
                    <Typography.Text strong>{name}</Typography.Text>
                  </Descriptions.Item>
                  <Descriptions.Item label={`所选驱动器（${selectedDrives.length}）`}>
                    {selectedDrives.length === 0 ? (
                      <Typography.Text type="secondary">未选择</Typography.Text>
                    ) : (
                      <Space size={[4, 4]} wrap>
                        {selectedDrives.map((d) => (
                          <Tag key={d} color="geekblue">
                            <MonoText>{d}</MonoText>
                          </Tag>
                        ))}
                      </Space>
                    )}
                  </Descriptions.Item>
                  <Descriptions.Item label={`所选存储槽（${selectedStorageSlots.length}）`}>
                    {selectedStorageSlots.length === 0 ? (
                      <Typography.Text type="secondary">未选择</Typography.Text>
                    ) : (
                      <Space size={[4, 4]} wrap>
                        {selectedStorageSlots.map((s) => (
                          <Tag key={s}>
                            <MonoText>{String(s)}</MonoText>
                          </Tag>
                        ))}
                      </Space>
                    )}
                  </Descriptions.Item>
                </Descriptions>

                <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                  若提交过程中网络中断或超时，系统将保留原操作编号以供核对，不会重复发起新请求。
                </Typography.Text>
              </Space>
            )}
          </>
        ) : (
          <Space direction="vertical" size={16} style={{ width: '100%' }}>
            <Descriptions bordered size="small" column={1}>
              <Descriptions.Item label="所属物理带库">{targetDisplayName}</Descriptions.Item>
              <Descriptions.Item label="逻辑带库 ID">
                <MonoText copyable>{editingRecord?.id}</MonoText>
              </Descriptions.Item>
              <Descriptions.Item label="当前修订号">
                <MonoText>{editingRecord ? String(editingRecord.revision) : '—'}</MonoText>
              </Descriptions.Item>
            </Descriptions>

            <div>
              <label
                htmlFor="ll-edit-name-input"
                style={{ display: 'block', marginBottom: 6, fontWeight: 500 }}
              >
                逻辑带库名称
              </label>
              <Input
                id="ll-edit-name-input"
                aria-label="逻辑带库名称"
                value={name}
                onChange={(e) => {
                  setName(e.target.value);
                  if (nameError) {
                    setNameError(null);
                  }
                }}
                placeholder="请输入逻辑带库名称"
                maxLength={255}
                disabled={submitting}
                status={nameError ? 'error' : undefined}
              />
              {nameError && (
                <Typography.Text type="danger" style={{ fontSize: 12, marginTop: 4, display: 'block' }}>
                  {nameError}
                </Typography.Text>
              )}
            </div>

            <Divider style={{ margin: '4px 0' }} />

            <div>
              <Typography.Title level={5} style={{ marginTop: 0, marginBottom: 8 }}>
                驱动器分配
              </Typography.Title>
              {renderDriveSelector()}
            </div>

            <Divider style={{ margin: '4px 0' }} />

            <div>
              <Typography.Title level={5} style={{ marginTop: 0, marginBottom: 8 }}>
                存储槽分配
              </Typography.Title>
              {renderStorageSlotSelector()}
            </div>

            {editDiff && (
              <>
                <Divider style={{ margin: '4px 0' }} />
                <Descriptions bordered size="small" column={1} title="变更差异预览">
                  <Descriptions.Item label="目标名称">
                    {editDiff.nameChanged ? (
                      <span>
                        {editingRecord?.name} → <Typography.Text strong>{name}</Typography.Text>
                      </span>
                    ) : (
                      <span>{name}（未变更）</span>
                    )}
                  </Descriptions.Item>
                  <Descriptions.Item label="新增驱动器">
                    {editDiff.addedDrives.length === 0 ? (
                      <Typography.Text type="secondary">无</Typography.Text>
                    ) : (
                      <Space size={[4, 4]} wrap>
                        {editDiff.addedDrives.map((d) => (
                          <Tag key={d} color="green">
                            + <MonoText>{d}</MonoText>
                          </Tag>
                        ))}
                      </Space>
                    )}
                  </Descriptions.Item>
                  <Descriptions.Item label="移除驱动器">
                    {editDiff.removedDrives.length === 0 ? (
                      <Typography.Text type="secondary">无</Typography.Text>
                    ) : (
                      <Space size={[4, 4]} wrap>
                        {editDiff.removedDrives.map((d) => (
                          <Tag key={d} color="red">
                            - <MonoText>{d}</MonoText>
                          </Tag>
                        ))}
                      </Space>
                    )}
                  </Descriptions.Item>
                  <Descriptions.Item label="新增存储槽">
                    {editDiff.addedSlots.length === 0 ? (
                      <Typography.Text type="secondary">无</Typography.Text>
                    ) : (
                      <Space size={[4, 4]} wrap>
                        {editDiff.addedSlots.map((s) => (
                          <Tag key={s} color="green">
                            + <MonoText>{String(s)}</MonoText>
                          </Tag>
                        ))}
                      </Space>
                    )}
                  </Descriptions.Item>
                  <Descriptions.Item label="移除存储槽">
                    {editDiff.removedSlots.length === 0 ? (
                      <Typography.Text type="secondary">无</Typography.Text>
                    ) : (
                      <Space size={[4, 4]} wrap>
                        {editDiff.removedSlots.map((s) => (
                          <Tag key={s} color="red">
                            - <MonoText>{String(s)}</MonoText>
                          </Tag>
                        ))}
                      </Space>
                    )}
                  </Descriptions.Item>
                </Descriptions>
              </>
            )}
          </Space>
        )}
      </Space>
    </Drawer>
  );
};
