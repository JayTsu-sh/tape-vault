import { previewPrefix } from './mockMode';
import { serializeCanonicalJson } from './canonicalJson';
import { ApiError, apiRequest, formatApiError } from './http';
import { isManagementTask, isTerminalTaskStatus, sameTaskIdentity } from './tasksApi';
import type { ManagementTask } from './tasksApi';

export const PENDING_INTENTS_STORAGE_KEY = previewPrefix + 'tape-vault.pending-intents.v1';

export type PendingIntentStatus = 'in_flight' | 'result_unknown' | 'accepted';

export type StatefulHttpMethod = 'POST' | 'PUT' | 'PATCH' | 'DELETE';

export interface PendingIntent {
  operation: string;
  librarySerial: string;
  namespace: string;
  epoch?: number;
  kind: string;
  summary: string;
  method: StatefulHttpMethod;
  path: string;
  /** Exact canonical JSON body string persisted before transmission for idempotent retry. */
  body: string;
  logicalLibrary?: string;
  statusPath?: string;
  createdAt: string;
  status: PendingIntentStatus;
  task?: ManagementTask;
  lastError?: string;
  /** True only for a task-specific not-found response in the original scope. */
  serverNotFound?: boolean;
}

export interface SubmitStatefulActionParams {
  operation: string;
  librarySerial: string;
  namespace: string;
  epoch?: number;
  kind: string;
  summary: string;
  method: StatefulHttpMethod;
  path: string;
  /** Object to serialize as canonical JSON, or an already-canonical JSON string. */
  body: unknown;
  logicalLibrary?: string;
  statusPath?: string;
}

export type StatefulActionOutcome<T = unknown> =
  | {
      outcome: 'confirmed';
      status: number;
      data: T;
      retainedIntent?: PendingIntent;
    }
  | {
      outcome: 'unknown';
      intent: PendingIntent;
      error: ApiError;
      /** Set when persisting the result_unknown intent to Storage failed. */
      persistenceError?: string;
    };

export type PendingIntentStatusCheckResult =
  | {
      state: 'terminal';
      task?: ManagementTask;
      data: Record<string, unknown>;
    }
  | {
      state: 'active';
      task?: ManagementTask;
      data: Record<string, unknown>;
    }
  | {
      state: 'not_found';
      intent: PendingIntent;
      error: ApiError;
    }
  | {
      state: 'unknown';
      intent: PendingIntent;
      error: ApiError;
    }
  | {
      state: 'no_status_endpoint';
      intent: PendingIntent;
    };

function resolveStorage(storage?: Storage): Storage | null {
  if (storage) {
    return storage;
  }
  try {
    if (typeof window !== 'undefined' && window.localStorage) {
      return window.localStorage;
    }
  } catch {
    return null;
  }
  return null;
}

export function isUnknownOutcomeError(err: unknown): err is ApiError {
  if (!(err instanceof ApiError)) {
    return false;
  }
  return err.isNetworkError || err.status === 0 || err.status === 408 || err.status >= 500;
}

export function loadPendingIntents(storage?: Storage): PendingIntent[] {
  const store = resolveStorage(storage);
  if (!store) {
    return [];
  }
  let raw: string | null;
  try {
    raw = store.getItem(PENDING_INTENTS_STORAGE_KEY);
  } catch {
    return [];
  }
  if (!raw) {
    return [];
  }
  try {
    const parsed = JSON.parse(raw);
    if (!Array.isArray(parsed)) {
      return [];
    }
    return parsed.filter(
      (item): item is PendingIntent =>
        Boolean(item) &&
        typeof item === 'object' &&
        typeof item.operation === 'string' &&
        typeof item.librarySerial === 'string' &&
        typeof item.namespace === 'string' &&
        typeof item.path === 'string' &&
        typeof item.body === 'string',
    );
  } catch {
    return [];
  }
}

export interface SavePendingIntentsResult {
  ok: boolean;
  error?: string;
}

function trySavePendingIntents(
  intents: PendingIntent[],
  storage?: Storage,
): SavePendingIntentsResult {
  const store = resolveStorage(storage);
  if (!store) {
    return { ok: false, error: '浏览器本地存储不可用' };
  }
  try {
    if (intents.length === 0) {
      store.removeItem(PENDING_INTENTS_STORAGE_KEY);
    } else {
      store.setItem(PENDING_INTENTS_STORAGE_KEY, JSON.stringify(intents));
    }
    return { ok: true };
  } catch (err) {
    return {
      ok: false,
      error: err instanceof Error ? err.message : String(err),
    };
  }
}

export function savePendingIntents(intents: PendingIntent[], storage?: Storage): boolean {
  return trySavePendingIntents(intents, storage).ok;
}

export function upsertPendingIntent(intent: PendingIntent, storage?: Storage): PendingIntent[] {
  const current = loadPendingIntents(storage);
  const idx = current.findIndex((item) => item.operation === intent.operation);
  const next =
    idx >= 0
      ? [...current.slice(0, idx), intent, ...current.slice(idx + 1)]
      : [intent, ...current];
  trySavePendingIntents(next, storage);
  return next;
}

export function removePendingIntent(operation: string, storage?: Storage): PendingIntent[] {
  const current = loadPendingIntents(storage);
  const next = current.filter((item) => item.operation !== operation);
  trySavePendingIntents(next, storage);
  return next;
}

export function dismissPendingIntent(operation: string, storage?: Storage): PendingIntent[] {
  const current = loadPendingIntents(storage);
  if (!current.some((item) => item.operation === operation && item.status === 'result_unknown' && item.serverNotFound)) {
    return current;
  }
  return removePendingIntent(operation, storage);
}

function receipt(intent: PendingIntent, value: unknown): Record<string, unknown> {
  const row = value as Record<string, unknown> | null;
  const body = JSON.parse(intent.body);
  const scoped = row && row.library_serial === intent.librarySerial && row.namespace === intent.namespace;
  let valid = false;
  if (scoped && row) {
    if (intent.kind === 'library-handoff-release') {
      valid = row.operation === intent.operation && row.release == null &&
        ['releasing', 'released', 'failed'].includes(String(row.phase));
    } else if (intent.kind === 'library-handoff-acquire') {
      valid = row.operation === intent.operation && typeof body.release === 'string' &&
        row.release === body.release && ['loading', 'blocked', 'online', 'failed'].includes(String(row.phase));
    } else if (intent.kind === 'logical-library-create') {
      valid = (row.logical_library as { id?: string } | undefined)?.id === intent.operation;
    } else if (intent.kind === 'logical-library-replace' || intent.kind === 'logical-library-delete') {
      const target = intent.path.slice(intent.path.lastIndexOf('/') + 1);
      const deleting = intent.kind === 'logical-library-delete';
      const id = (row.logical_library as { id?: string } | undefined)?.id ?? row.id;
      valid = row.operation === intent.operation && row.deleted === deleting && id === target;
    } else if (intent.kind === 'pool-create-empty') {
      valid = (row.pool as { id?: string } | undefined)?.id === intent.operation;
    } else if (intent.kind === 'pool-create') {
      valid = row.id === intent.operation &&
        ['queued', 'running', 'succeeded', 'blocked', 'failed', 'cancelled'].includes(String(row.status));
    } else {
      valid = intent.epoch !== undefined && sameTaskIdentity(row, {
        library_serial: intent.librarySerial, namespace: intent.namespace,
        operation: intent.operation, epoch: intent.epoch,
      });
    }
  }
  if (!row || !valid) {
    throw new ApiError({status: 502, error: 'receipt_mismatch', detail: '回执缺失或与原请求不符', rawBody: ''});
  }
  return row;
}

async function executeIntentRequest<T>(
  intent: PendingIntent,
  storage?: Storage,
): Promise<StatefulActionOutcome<T>> {
  const inFlight: PendingIntent = {
    ...intent,
    status: 'in_flight',
    serverNotFound: false,
  };
  upsertPendingIntent(inFlight, storage);

  try {
    const res = await apiRequest<T>(inFlight.path, {
      method: inFlight.method,
      namespace: inFlight.namespace,
      logicalLibrary: inFlight.logicalLibrary,
      rawBody: inFlight.body,
    });
    const verified = receipt(inFlight, res.data);
    let retainedIntent: PendingIntent | undefined;
    if (inFlight.kind === 'media-move' && isManagementTask(verified) && !isTerminalTaskStatus(verified.status)) {
      retainedIntent = { ...inFlight, status: 'accepted', task: verified };
      upsertPendingIntent(retainedIntent, storage);
    } else if (inFlight.kind === 'library-handoff-acquire'  && ['loading', 'blocked'].includes(String(verified.phase))) {
      upsertPendingIntent({ ...inFlight, status: 'result_unknown' }, storage);
    } else {
      removePendingIntent(inFlight.operation, storage);
    }
    return {
      outcome: 'confirmed',
      status: res.status,
      data: res.data,
      retainedIntent,
    };
  } catch (err) {
    if (err instanceof ApiError && (isUnknownOutcomeError(err) || intent.status === 'result_unknown')) {
      const unknownIntent: PendingIntent = {
        ...inFlight,
        status: 'result_unknown',
        lastError: formatApiError(err),
      };
      const current = loadPendingIntents(storage);
      const idx = current.findIndex((item) => item.operation === unknownIntent.operation);
      const next =
        idx >= 0
          ? [...current.slice(0, idx), unknownIntent, ...current.slice(idx + 1)]
          : [unknownIntent, ...current];
      const saved = trySavePendingIntents(next, storage);
      return {
        outcome: 'unknown',
        intent: unknownIntent,
        error: err,
        persistenceError: saved.ok ? undefined : saved.error,
      };
    }
    // Definite non-admission rejection (4xx other than 408) -> remove pending intent and rethrow
    removePendingIntent(inFlight.operation, storage);
    throw err;
  }
}

export async function submitStatefulAction<T = unknown>(
  params: SubmitStatefulActionParams,
  storage?: Storage,
): Promise<StatefulActionOutcome<T>> {
  const canonicalBody =
    typeof params.body === 'string' ? params.body : serializeCanonicalJson(params.body);

  const intent: PendingIntent = {
    operation: params.operation,
    librarySerial: params.librarySerial,
    namespace: params.namespace,
    epoch: params.epoch,
    kind: params.kind,
    summary: params.summary,
    method: params.method,
    path: params.path,
    body: canonicalBody,
    logicalLibrary: params.logicalLibrary,
    statusPath: params.statusPath,
    createdAt: new Date().toISOString(),
    status: 'in_flight',
  };

  const prior = loadPendingIntents(storage).find((row) => row.operation === intent.operation);
  if (prior?.status === 'accepted') throw Error('任务已受理，请查询原任务状态');
  if (prior && (prior.body !== intent.body || prior.path !== intent.path ||
      prior.namespace !== intent.namespace || prior.librarySerial !== intent.librarySerial ||
      prior.method !== intent.method || prior.logicalLibrary !== intent.logicalLibrary)) {
    throw Error('原操作编号已绑定其他请求');
  }
  return executeIntentRequest<T>(prior ? { ...prior, status: 'result_unknown' } : intent, storage);
}

/**
 * Re-submits an existing PendingIntent using the EXACT SAME operation UUID and canonical JSON body.
 */
export async function retryPendingIntent<T = unknown>(
  intent: PendingIntent,
  storage?: Storage,
): Promise<StatefulActionOutcome<T>> {
  const latest = loadPendingIntents(storage).find((item) => item.operation === intent.operation) ?? intent;
  if (latest.status === 'accepted') throw Error('任务已受理，请查询原任务状态');
  return executeIntentRequest<T>({ ...latest, status: 'result_unknown' }, storage);
}

export function resolveIntentStatusPath(intent: PendingIntent): string | null {
  if (intent.statusPath) {
    return intent.statusPath;
  }
  if (intent.epoch !== undefined && intent.epoch > 0) {
    return `/libraries/${encodeURIComponent(intent.librarySerial)}/admin/tasks/${intent.epoch}/${encodeURIComponent(intent.operation)}`;
  }
  return null;
}

function classifyNonTaskStatus(data: Record<string, unknown>): 'active' | 'terminal' {
  // A blocked handoff can require replaying the original operation.
  if (typeof data.phase === 'string') {
    const phase = data.phase.toLowerCase();
    return phase === 'releasing' || phase === 'loading' || phase === 'blocked' ? 'active' : 'terminal';
  }
  // Pool creation / logical library receipt: queued | running | pending | in_progress (active) vs terminal
  if (typeof data.status === 'string') {
    const status = data.status.toLowerCase();
    return status === 'queued' ||
      status === 'running' ||
      status === 'pending' ||
      status === 'in_progress'
      ? 'active'
      : 'terminal';
  }
  return 'terminal';
}

export async function queryPendingIntentStatus(
  intent: PendingIntent,
  storage?: Storage,
  signal?: AbortSignal,
): Promise<PendingIntentStatusCheckResult> {
  const latest = () => loadPendingIntents(storage).find((item) => item.operation === intent.operation);
  const before = latest();
  const statusPath = resolveIntentStatusPath(intent);
  if (!statusPath) {
    return { state: 'no_status_endpoint', intent };
  }

  try {
    const res = await apiRequest<Record<string, unknown>>(statusPath, {
      method: 'GET',
      namespace: intent.namespace,
      logicalLibrary: intent.logicalLibrary,
      silent: true,
      signal,
    });

    signal?.throwIfAborted();
    const data = receipt(intent, res.data);

    if (isManagementTask(data)) {
      if (isTerminalTaskStatus(data.status)) {
        // Only remove from pending ledger once server confirms terminal state
        removePendingIntent(intent.operation, storage);
        return { state: 'terminal', task: data, data: data as unknown as Record<string, unknown> };
      }
      // A terminal result in another tab may already have cleared this record.
      if (!before || latest()) upsertPendingIntent(
        { ...(latest() ?? intent), status: 'accepted', task: data, serverNotFound: false, lastError: undefined },
        storage,
      );
      return { state: 'active', task: data, data: data as unknown as Record<string, unknown> };
    }

    const kindState = classifyNonTaskStatus(data);
    if (kindState === 'terminal') {
      removePendingIntent(intent.operation, storage);
    } else {
      upsertPendingIntent(
        { ...intent, serverNotFound: false, lastError: undefined },
        storage,
      );
    }
    return { state: kindState, data };
  } catch (err) {
    signal?.throwIfAborted();
    const current = latest();
    // A concurrent sender or status query owns any newer shared record.
    const canWrite = JSON.stringify(before) === JSON.stringify(current);
    const observed = current ?? before ?? intent;
    if (canWrite && observed.status === 'result_unknown' &&
        err instanceof ApiError && err.status === 404 && err.error === 'task_not_found'  && !intent.kind.startsWith('library-handoff-')) {
      const updated: PendingIntent = {
        ...intent,
        status: 'result_unknown',
        serverNotFound: true,
        lastError: formatApiError(err),
      };
      upsertPendingIntent(updated, storage);
      return { state: 'not_found', intent: updated, error: err };
    }

    const apiErr =
      err instanceof ApiError
        ? err
        : new ApiError({
            status: 0,
            error: 'network_error',
            detail: String(err),
            rawBody: '',
            isNetworkError: true,
          });
    const updated: PendingIntent = {
      ...observed,
      serverNotFound: false,
      lastError: formatApiError(apiErr),
    };
    if (canWrite && observed.status === 'result_unknown') upsertPendingIntent(updated, storage);
    return { state: 'unknown', intent: updated, error: apiErr };
  }
}
