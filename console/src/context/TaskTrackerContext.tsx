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
  retryPendingIntent,
  submitStatefulAction,
} from '@/services/pendingIntents';
import type {
  PendingIntent,
  PendingIntentStatusCheckResult,
  StatefulActionOutcome,
  SubmitStatefulActionParams,
} from '@/services/pendingIntents';
import { getTask, isManagementTask, isTerminalTaskStatus } from '@/services/tasksApi';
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
  submitManagedMutation: <T = ManagementTask>(
    params: SubmitStatefulActionParams,
  ) => Promise<StatefulActionOutcome<T>>;
  retryIntent: <T = unknown>(intent: PendingIntent) => Promise<StatefulActionOutcome<T>>;
  checkIntentStatus: (intent: PendingIntent) => Promise<PendingIntentStatusCheckResult>;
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
  const [trackedTasks, setTrackedTasks] = useState<ManagementTask[]>([]);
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

  const syncPendingFromStorage = useCallback(() => {
    setPendingIntents(loadPendingIntents(storage));
  }, [storage]);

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
      stoppedPollingOpsRef.current.delete(task.operation);
      pollFailureStateRef.current.delete(task.operation);
      setTrackedTasks((prev) => {
        const idx = prev.findIndex((item) => item.operation === task.operation);
        if (idx >= 0) {
          const next = [...prev];
          next[idx] = task;
          return next;
        }
        return [task, ...prev];
      });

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
    [api, renderJumpButton],
  );

  const mergeInMemoryPendingIntent = useCallback((intent: PendingIntent) => {
    setPendingIntents((prev) => {
      const idx = prev.findIndex((item) => item.operation === intent.operation);
      if (idx >= 0) {
        return [...prev.slice(0, idx), intent, ...prev.slice(idx + 1)];
      }
      return [intent, ...prev];
    });
  }, []);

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
        [...loadPendingIntents(storage), ...pendingIntents].some((intent) =>
          intent.operation !== params.operation &&
          resource(intent.kind, intent.librarySerial, intent.namespace, parse(intent.body)?.change?.barcode) === key) ||
        trackedTasksRef.current.some((task) => !isTerminalTaskStatus(task.status) &&
          resource(String(task.request?.change?.kind ?? ''), task.library_serial, task.namespace, task.request?.change?.barcode) === key))) {
        throw Error('该资源已有未结束的操作，请核对原操作');
      }
      if (key) submittingResources.current.add(key);
      try {
        const result = await submitStatefulAction<T>(params, storage);
        syncPendingFromStorage();
        if (result.outcome === 'confirmed') {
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
    [api, mergeInMemoryPendingIntent, pendingIntents, renderJumpButton, storage, syncPendingFromStorage, trackTask],
  );

  const retryIntent = useCallback(
    async <T = unknown>(intent: PendingIntent): Promise<StatefulActionOutcome<T>> => {
      try {
        const result = await retryPendingIntent<T>(intent, storage);
        syncPendingFromStorage();
        if (result.outcome === 'confirmed' && isManagementTask(result.data)) {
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
    async (intent: PendingIntent): Promise<PendingIntentStatusCheckResult> => {
      const result = await queryPendingIntentStatus(intent, storage);
      syncPendingFromStorage();
      if (result.state === 'active' && result.task) {
        trackTask(result.task, { silent: true });
      } else if (result.state === 'terminal' && result.task) {
        trackTask(result.task, { silent: true });
        notifyTerminalListeners(result.task);
      }
      return result;
    },
    [notifyTerminalListeners, storage, syncPendingFromStorage, trackTask],
  );

  const dismissIntent = useCallback(
    (operation: string) => {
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
        if (
          pollingOpsRef.current.has(task.operation) ||
          stoppedPollingOpsRef.current.has(task.operation)
        ) {
          return;
        }
        const failState = pollFailureStateRef.current.get(task.operation);
        if (failState && now < failState.nextPollAt) {
          return;
        }
        pollingOpsRef.current.add(task.operation);
        void getTask(task.library_serial, task.namespace, task.epoch, task.operation, {
          silent: true,
        })
          .then((updated) => {
            if (disposed) {
              return;
            }
            pollFailureStateRef.current.delete(task.operation);
            const becameTerminal =
              !isTerminalTaskStatus(task.status) && isTerminalTaskStatus(updated.status);
            setTrackedTasks((prev) =>
              prev.map((item) => (item.operation === updated.operation ? updated : item)),
            );
            if (becameTerminal) {
              removePendingIntent(updated.operation, storage);
              syncPendingFromStorage();
              emitTerminalNotification(updated);
              notifyTerminalListeners(updated);
            }
          })
          .catch((err) => {
            if (disposed) {
              return;
            }
            if (isPermanentPollError(err)) {
              stoppedPollingOpsRef.current.add(task.operation);
              pollFailureStateRef.current.delete(task.operation);
              api.error({
                message: '管理任务状态轮询已停止',
                description: `操作 ID：${task.operation}；服务端返回不可恢复错误：${formatApiError(err)}`,
                btn: renderJumpButton(),
                placement: 'topRight',
              });
              return;
            }
            const prevFailures = pollFailureStateRef.current.get(task.operation)?.consecutiveFailures ?? 0;
            const consecutiveFailures = prevFailures + 1;
            if (consecutiveFailures >= MAX_CONSECUTIVE_POLL_FAILURES) {
              stoppedPollingOpsRef.current.add(task.operation);
              pollFailureStateRef.current.delete(task.operation);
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
              pollFailureStateRef.current.set(task.operation, {
                consecutiveFailures,
                nextPollAt: Date.now() + backoffMs,
              });
            }
          })
          .finally(() => {
            pollingOpsRef.current.delete(task.operation);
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
    emitTerminalNotification,
    notifyTerminalListeners,
    renderJumpButton,
    storage,
    syncPendingFromStorage,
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
