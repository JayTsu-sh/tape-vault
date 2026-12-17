import React, {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
} from 'react';
import { Button, notification } from 'antd';
import { ApiError, formatApiError } from '@/services/http';
import {
  dismissPendingIntent,
  loadPendingIntents,
  queryPendingIntentStatus,
  removePendingIntent,
  PENDING_INTENTS_STORAGE_KEY,
  retryPendingIntent,
  submitStatefulAction,
} from '@/services/pendingIntents';
import type {
  PendingIntent,
  PendingIntentStatusCheckResult,
  StatefulActionOutcome,
  SubmitStatefulActionParams,
} from '@/services/pendingIntents';
import { getTask, isManagementTask, isTerminalTaskStatus, sameTaskIdentity, taskIdentity } from '@/services/tasksApi';
import type { ManagementTask } from '@/services/tasksApi';

export const TASK_POLL_INTERVAL_MS = 3000;
export const MAX_CONSECUTIVE_POLL_FAILURES = 5;
const MAX_POLL_BACKOFF_MS = 30000;

function isPermanentPollError(err: unknown): boolean {
  return (
    err instanceof ApiError &&
    (err.status === 400 || err.status === 404 || err.status === 405 || err.status === 409)
  );
}

export interface TrackTaskOptions {
  silent?: boolean;
  summary?: string;
}

export type TaskTerminalListener = (task: ManagementTask) => void;

export interface TaskTrackerContextValue {
  trackedTasks: ManagementTask[];
  activeTasks: ManagementTask[];
  activeCount: number;
  pendingIntents: PendingIntent[];
  pendingCount: number;
  drawerOpen: boolean;
  openDrawer: () => void;
  closeDrawer: () => void;
  trackTask: (task: ManagementTask, options?: TrackTaskOptions) => void;
  observeTask: (task: ManagementTask) => void;
  submitManagedMutation: <T = ManagementTask>(
    params: SubmitStatefulActionParams,
  ) => Promise<StatefulActionOutcome<T>>;
  retryIntent: <T = unknown>(intent: PendingIntent) => Promise<StatefulActionOutcome<T>>;
  checkIntentStatus: (intent: PendingIntent, signal?: AbortSignal) => Promise<PendingIntentStatusCheckResult>;
  dismissIntent: (operation: string) => void;
  clearCompletedTasks: () => void;
  subscribeTaskTerminal: (listener: TaskTerminalListener) => () => void;
}

const TaskTrackerContext = createContext<TaskTrackerContextValue | null>(null);

export interface TaskTrackerProviderProps {
  children: React.ReactNode;
  storage?: Storage;
  onNavigateToTasks?: () => void;
}

function getTaskKind(task: ManagementTask): string {
  const kind = task.request?.change?.kind;
  return typeof kind === 'string' && kind.length > 0 ? kind : 'management';
}

function extractTaskErrorText(task: ManagementTask): string | undefined {
  if (!task.result || typeof task.result !== 'object') {
    return undefined;
  }
  const err = task.result.error;
  const detail = task.result.detail;
  if (typeof err === 'string' && typeof detail === 'string' && detail !== err) {
    return `${err}：${detail}`;
  }
  if (typeof detail === 'string') {
    return detail;
  }
  if (typeof err === 'string') {
    return err;
  }
  return undefined;
}

export const TaskTrackerProvider: React.FC<TaskTrackerProviderProps> = ({
  children,
  storage,
  onNavigateToTasks,
}) => {
  const [api, contextHolder] = notification.useNotification();
  const [trackedTasks, setTrackedTasks] = useState<ManagementTask[]>(() =>
    loadPendingIntents(storage).flatMap((intent) => intent.status === 'accepted' && isManagementTask(intent.task) ? [intent.task] : []),
  );
  const [pendingIntents, setPendingIntents] = useState<PendingIntent[]>(() =>
    loadPendingIntents(storage),
  );
  const [drawerOpen, setDrawerOpen] = useState(false);

  const trackedTasksRef = useRef<ManagementTask[]>(trackedTasks);
  trackedTasksRef.current = trackedTasks;

  const pollingOpsRef = useRef<Set<string>>(new Set());
  const stoppedPollingOpsRef = useRef<Set<string>>(new Set());
  const pollFailureStateRef = useRef<
    Map<string, { consecutiveFailures: number; nextPollAt: number }>
  >(new Map());
  const terminalListenersRef = useRef<Set<TaskTerminalListener>>(new Set());

  const openDrawer = useCallback(() => setDrawerOpen(true), []);
  const closeDrawer = useCallback(() => setDrawerOpen(false), []);

  const memoryPending = useRef(new Map<string, PendingIntent>());

  const syncPendingFromStorage = useCallback(() => {
    const saved = new Map(loadPendingIntents(storage).map((item) => [item.operation, item]));
    memoryPending.current.forEach((item, operation) => saved.set(operation, item));
    setPendingIntents([...saved.values()]);
    const restored = [...saved.values()].flatMap((intent) =>
      intent.status === 'accepted' && isManagementTask(intent.task) &&
      !trackedTasksRef.current.some((task) => sameTaskIdentity(intent.task, task)) ? [intent.task] : [],
    );
    if (restored.length) {
      trackedTasksRef.current = [...trackedTasksRef.current, ...restored];
      setTrackedTasks(trackedTasksRef.current);
    }
  }, [storage]);

  useEffect(() => {
    const refresh = (event: StorageEvent) => {
      if (!event.key || event.key === PENDING_INTENTS_STORAGE_KEY) syncPendingFromStorage();
    };
    window.addEventListener('storage', refresh);
    return () => window.removeEventListener('storage', refresh);
  }, [syncPendingFromStorage]);

  const subscribeTaskTerminal = useCallback((listener: TaskTerminalListener) => {
    terminalListenersRef.current.add(listener);
    return () => {
      terminalListenersRef.current.delete(listener);
    };
  }, []);

  const notifyTerminalListeners = useCallback((task: ManagementTask) => {
    terminalListenersRef.current.forEach((listener) => {
      try {
        listener(task);
      } catch {
        // Listener errors must never disrupt polling
      }
    });
  }, []);

  const renderJumpButton = useCallback(() => {
    if (!onNavigateToTasks) {
      return undefined;
    }
    return (
      <Button
        type="link"
        size="small"
        style={{ padding: 0 }}
        onClick={() => {
          onNavigateToTasks();
        }}
      >
        前往管理任务
      </Button>
    );
  }, [onNavigateToTasks]);

  const emitTerminalNotification = useCallback(
    (task: ManagementTask) => {
      const kind = getTaskKind(task);
      if (task.status === 'succeeded') {
        api.success({
          message: `管理任务已完成（${kind}）`,
          description: `操作 ID：${task.operation}`,
          btn: renderJumpButton(),
          placement: 'topRight',
        });
      } else if (task.status === 'failed') {
        const errText = extractTaskErrorText(task);
        api.error({
          message: `管理任务执行失败（${kind}）`,
          description: errText
            ? `操作 ID：${task.operation}；原因：${errText}`
            : `操作 ID：${task.operation}`,
          btn: renderJumpButton(),
          placement: 'topRight',
        });
      } else if (task.status === 'cancelled') {
        api.warning({
          message: `管理任务已取消（${kind}）`,
          description: `操作 ID：${task.operation}`,
          btn: renderJumpButton(),
          placement: 'topRight',
        });
      }
    },
    [api, renderJumpButton],
  );

  const trackTask = useCallback(
    (task: ManagementTask, options?: TrackTaskOptions) => {
      if (!isManagementTask(task)) return;
      const key = taskIdentity(task);
      const prev = trackedTasksRef.current;
      const previous = prev.find((item) => sameTaskIdentity(task, item));
      if (previous && isTerminalTaskStatus(previous.status)) return;
      stoppedPollingOpsRef.current.delete(key);
      pollFailureStateRef.current.delete(key);
      const next = previous ? prev.map((item) => item === previous ? task : item) : [task, ...prev];
      trackedTasksRef.current = next;
      setTrackedTasks(next);
      if (isTerminalTaskStatus(task.status)) {
        const pending = memoryPending.current.get(task.operation) ??
          loadPendingIntents(storage).find((intent) => intent.operation === task.operation);
        if (pending && pending.librarySerial === task.library_serial &&
            pending.namespace === task.namespace && pending.epoch === task.epoch) {
          memoryPending.current.delete(task.operation);
          removePendingIntent(task.operation, storage);
          syncPendingFromStorage();
        }
        if (previous) {
          emitTerminalNotification(task);
          notifyTerminalListeners(task);
        }
      }

      if (!options?.silent && !isTerminalTaskStatus(task.status)) {
        const kind = options?.summary ?? getTaskKind(task);
        api.info({
          message: `已受理管理任务（${kind}）`,
          description: `操作 ID：${task.operation}`,
          btn: renderJumpButton(),
          placement: 'topRight',
        });
      }
    },
    [api, emitTerminalNotification, notifyTerminalListeners, renderJumpButton, storage, syncPendingFromStorage],
  );

  const observeTask = useCallback((task: ManagementTask) => {
    if (trackedTasksRef.current.some((previous) => sameTaskIdentity(task, previous))) {
      trackTask(task, { silent: true });
    }
  }, [trackTask]);

  const mergeInMemoryPendingIntent = useCallback((intent: PendingIntent) => {
    memoryPending.current.set(intent.operation, intent);
    syncPendingFromStorage();
  }, [syncPendingFromStorage]);

  const submittingResources = useRef(new Set<string>());

  const submitManagedMutation = useCallback(
    async <T = ManagementTask>(
      params: SubmitStatefulActionParams,
    ): Promise<StatefulActionOutcome<T>> => {
      const resource = (kind: string, serial: string, namespace: string, barcode?: unknown) => {
        if (kind !== 'logical-library-create' && (kind !== 'media-move' || !barcode)) return null;
        return JSON.stringify([serial, namespace, kind, barcode ?? null]);
      };
      const parse = (body: unknown) => typeof body === 'string' ? JSON.parse(body) : body;
      const key = resource(params.kind, params.librarySerial, params.namespace, parse(params.body)?.change?.barcode);
      if (key && (submittingResources.current.has(key) ||
        [...loadPendingIntents(storage), ...memoryPending.current.values()].some((intent) =>
          intent.operation !== params.operation &&
          resource(intent.kind, intent.librarySerial, intent.namespace, parse(intent.body)?.change?.barcode) === key) ||
        trackedTasksRef.current.some((task) => !isTerminalTaskStatus(task.status) &&
          resource(String(task.request?.change?.kind ?? ''), task.library_serial, task.namespace, task.request?.change?.barcode) === key))) {
        throw Error('该资源已有未结束的操作，请核对原操作');
      }
      if (key) submittingResources.current.add(key);
      try {
        const result = await submitStatefulAction<T>(params, storage);
        if (result.outcome === 'confirmed' || !result.persistenceError) memoryPending.current.delete(params.operation);
        syncPendingFromStorage();
        if (result.outcome === 'confirmed') {
          if (result.retainedIntent && !loadPendingIntents(storage).some((item) =>
            item.operation === params.operation && item.status === 'accepted')) {
            mergeInMemoryPendingIntent(result.retainedIntent);
          }
          if (isManagementTask(result.data)) {
            trackTask(result.data, { summary: params.summary });
          }
        } else if (result.persistenceError) {
          mergeInMemoryPendingIntent(result.intent);
          api.error({
            message: '请求结果未知，且本地持久化待核对意图失败',
            description: `原操作 ID：${params.operation}（${params.summary}）。浏览器本地存储写入失败（${result.persistenceError}），请立即记录该原操作 ID，切勿发起新操作。`,
            btn: renderJumpButton(),
            placement: 'topRight',
          });
        } else {
          api.warning({
            message: '请求结果未知，已保留为待核对意图',
            description: `操作 ID：${params.operation}（${params.summary}）。请前往「管理任务」页核对状态或按原 ID 重试。`,
            btn: renderJumpButton(),
            placement: 'topRight',
          });
        }
        return result;
      } catch (err) {
        syncPendingFromStorage();
        throw err;
      } finally {
        if (key) submittingResources.current.delete(key);
      }
    },
    [api, mergeInMemoryPendingIntent, renderJumpButton, storage, syncPendingFromStorage, trackTask],
  );

  const retryIntent = useCallback(
    async <T = unknown>(intent: PendingIntent): Promise<StatefulActionOutcome<T>> => {
      try {
        const result = await retryPendingIntent<T>(intent, storage);
        if (result.outcome === 'confirmed' || !result.persistenceError) memoryPending.current.delete(intent.operation);
        syncPendingFromStorage();
        if (result.outcome === 'confirmed' && isManagementTask(result.data)) {
          if (result.retainedIntent && !loadPendingIntents(storage).some((item) =>
            item.operation === intent.operation && item.status === 'accepted')) {
            mergeInMemoryPendingIntent(result.retainedIntent);
          }
          trackTask(result.data, { summary: intent.summary });
        } else if (result.outcome === 'unknown' && result.persistenceError) {
          mergeInMemoryPendingIntent(result.intent);
          api.error({
            message: '重试结果仍未知，且本地持久化失败',
            description: `原操作 ID：${intent.operation}（${intent.summary}）。本地存储写入失败（${result.persistenceError}），请手动记录原操作 ID。`,
            btn: renderJumpButton(),
            placement: 'topRight',
          });
        }
        return result;
      } catch (err) {
        syncPendingFromStorage();
        throw err;
      }
    },
    [api, mergeInMemoryPendingIntent, renderJumpButton, storage, syncPendingFromStorage, trackTask],
  );

  const checkIntentStatus = useCallback(
    async (intent: PendingIntent, signal?: AbortSignal): Promise<PendingIntentStatusCheckResult> => {
      const result = await queryPendingIntentStatus(intent, storage, signal);
      if (result.state === 'terminal') memoryPending.current.delete(intent.operation);
      syncPendingFromStorage();
      if (result.state === 'active' && result.task) {
        trackTask(result.task, { silent: true });
      } else if (result.state === 'terminal' && result.task) {
        trackTask(result.task, { silent: true });
      }
      return result;
    },
    [storage, syncPendingFromStorage, trackTask],
  );

  const dismissIntent = useCallback(
    (operation: string) => {
      memoryPending.current.delete(operation);
      dismissPendingIntent(operation, storage);
      syncPendingFromStorage();
    },
    [storage, syncPendingFromStorage],
  );

  const clearCompletedTasks = useCallback(() => {
    setTrackedTasks((prev) => prev.filter((task) => !isTerminalTaskStatus(task.status)));
  }, []);

  const activeTasks = useMemo(
    () => trackedTasks.filter((task) => !isTerminalTaskStatus(task.status)),
    [trackedTasks],
  );
  const activeCount = activeTasks.length;

  useEffect(() => {
    if (activeCount === 0) {
      return undefined;
    }

    let disposed = false;

    const pollOnce = () => {
      const now = Date.now();
      const currentActive = trackedTasksRef.current.filter(
        (task) => !isTerminalTaskStatus(task.status),
      );
      currentActive.forEach((task) => {
        const key = taskIdentity(task);
        if (
          pollingOpsRef.current.has(key) ||
          stoppedPollingOpsRef.current.has(key)
        ) {
          return;
        }
        const failState = pollFailureStateRef.current.get(key);
        if (failState && now < failState.nextPollAt) {
          return;
        }
        pollingOpsRef.current.add(key);
        void getTask(task.library_serial, task.namespace, task.epoch, task.operation, {
          silent: true,
        })
          .then((updated) => {
            if (disposed) {
              return;
            }
            if (!sameTaskIdentity(updated, task)) throw Error('任务轮询回执身份不符');
            observeTask(updated);
          })
          .catch((err) => {
            if (disposed) {
              return;
            }
            if (isPermanentPollError(err)) {
              stoppedPollingOpsRef.current.add(key);
              pollFailureStateRef.current.delete(key);
              api.error({
                message: '管理任务状态轮询已停止',
                description: `操作 ID：${task.operation}；服务端返回不可恢复错误：${formatApiError(err)}`,
                btn: renderJumpButton(),
                placement: 'topRight',
              });
              return;
            }
            const prevFailures = pollFailureStateRef.current.get(key)?.consecutiveFailures ?? 0;
            const consecutiveFailures = prevFailures + 1;
            if (consecutiveFailures >= MAX_CONSECUTIVE_POLL_FAILURES) {
              stoppedPollingOpsRef.current.add(key);
              pollFailureStateRef.current.delete(key);
              api.warning({
                message: '管理任务轮询连续失败，已暂停自动刷新',
                description: `操作 ID：${task.operation}（连续失败 ${consecutiveFailures} 次）：${formatApiError(err)}`,
                btn: renderJumpButton(),
                placement: 'topRight',
              });
            } else {
              const backoffMs = Math.min(
                TASK_POLL_INTERVAL_MS * 2 ** consecutiveFailures,
                MAX_POLL_BACKOFF_MS,
              );
              pollFailureStateRef.current.set(key, {
                consecutiveFailures,
                nextPollAt: Date.now() + backoffMs,
              });
            }
          })
          .finally(() => {
            pollingOpsRef.current.delete(key);
          });
      });
    };

    const timer = window.setInterval(pollOnce, TASK_POLL_INTERVAL_MS);

    return () => {
      disposed = true;
      window.clearInterval(timer);
    };
  }, [
    activeCount,
    api,
    observeTask,
    renderJumpButton,
  ]);

  const value = useMemo<TaskTrackerContextValue>(
    () => ({
      trackedTasks,
      activeTasks,
      activeCount,
      pendingIntents,
      pendingCount: pendingIntents.length,
      drawerOpen,
      openDrawer,
      closeDrawer,
      trackTask,
      observeTask,
      submitManagedMutation,
      retryIntent,
      checkIntentStatus,
      dismissIntent,
      clearCompletedTasks,
      subscribeTaskTerminal,
    }),
    [
      trackedTasks,
      activeTasks,
      activeCount,
      pendingIntents,
      drawerOpen,
      openDrawer,
      closeDrawer,
      trackTask,
      observeTask,
      submitManagedMutation,
      retryIntent,
      checkIntentStatus,
      dismissIntent,
      clearCompletedTasks,
      subscribeTaskTerminal,
    ],
  );

  return (
    <TaskTrackerContext.Provider value={value}>
      {contextHolder}
      {children}
    </TaskTrackerContext.Provider>
  );
};

export function useTaskTracker(): TaskTrackerContextValue {
  const ctx = useContext(TaskTrackerContext);
  if (!ctx) {
    throw new Error('useTaskTracker must be used within a TaskTrackerProvider');
  }
  return ctx;
}
