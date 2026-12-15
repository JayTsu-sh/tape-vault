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
import {
  dismissPendingIntent,
  loadPendingIntents,
  queryPendingIntentStatus,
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

  const submitManagedMutation = useCallback(
    async <T = ManagementTask>(
      params: SubmitStatefulActionParams,
    ): Promise<StatefulActionOutcome<T>> => {
      try {
        const result = await submitStatefulAction<T>(params, storage);
        syncPendingFromStorage();
        if (result.outcome === 'confirmed') {
          if (isManagementTask(result.data)) {
            trackTask(result.data, { summary: params.summary });
          }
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
      }
    },
    [api, renderJumpButton, storage, syncPendingFromStorage, trackTask],
  );

  const retryIntent = useCallback(
    async <T = unknown>(intent: PendingIntent): Promise<StatefulActionOutcome<T>> => {
      try {
        const result = await retryPendingIntent<T>(intent, storage);
        syncPendingFromStorage();
        if (result.outcome === 'confirmed' && isManagementTask(result.data)) {
          trackTask(result.data, { summary: intent.summary });
        }
        return result;
      } catch (err) {
        syncPendingFromStorage();
        throw err;
      }
    },
    [storage, syncPendingFromStorage, trackTask],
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
      const currentActive = trackedTasksRef.current.filter(
        (task) => !isTerminalTaskStatus(task.status),
      );
      currentActive.forEach((task) => {
        if (pollingOpsRef.current.has(task.operation)) {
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
            const becameTerminal =
              !isTerminalTaskStatus(task.status) && isTerminalTaskStatus(updated.status);
            setTrackedTasks((prev) =>
              prev.map((item) => (item.operation === updated.operation ? updated : item)),
            );
            if (becameTerminal) {
              emitTerminalNotification(updated);
              notifyTerminalListeners(updated);
            }
          })
          .catch(() => {
            // Transient polling errors keep the task active for the next tick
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
  }, [activeCount, emitTerminalNotification, notifyTerminalListeners]);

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
