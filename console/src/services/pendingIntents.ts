import { previewPrefix } from './mockMode';
import { serializeCanonicalJson } from './canonicalJson';
import { ApiError, apiRequest, formatApiError } from './http';
import { isManagementTask, isTerminalTaskStatus } from './tasksApi';
import type { ManagementTask } from './tasksApi';

export const PENDING_INTENTS_STORAGE_KEY = previewPrefix + 'tape-vault.pending-intents.v1';

export type PendingIntentStatus = 'in_flight' | 'result_unknown';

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
  lastError?: string;
  /** True only after server explicitly returns 404 (confirmed not admitted). */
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
  return removePendingIntent(operation, storage);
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
    removePendingIntent(inFlight.operation, storage);
    return {
      outcome: 'confirmed',
      status: res.status,
      data: res.data,
    };
  } catch (err) {
    if (isUnknownOutcomeError(err)) {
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

  return executeIntentRequest<T>(intent, storage);
}

/**
 * Re-submits an existing PendingIntent using the EXACT SAME operation UUID and canonical JSON body.
 */
export async function retryPendingIntent<T = unknown>(
  intent: PendingIntent,
  storage?: Storage,
): Promise<StatefulActionOutcome<T>> {
  return executeIntentRequest<T>(intent, storage);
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
  // Library Handoff: phase = releasing | loading (active) vs released | acquired | blocked | online | failed (terminal)
  if (typeof data.phase === 'string') {
    const phase = data.phase.toLowerCase();
    return phase === 'releasing' || phase === 'loading' ? 'active' : 'terminal';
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
): Promise<PendingIntentStatusCheckResult> {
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
    });

    const data = res.data ?? {};

    if (isManagementTask(data)) {
      if (isTerminalTaskStatus(data.status)) {
        // Only remove from pending ledger once server confirms terminal state
        removePendingIntent(intent.operation, storage);
        return { state: 'terminal', task: data, data: data as unknown as Record<string, unknown> };
      }
      // Keep active non-terminal intent in Storage until terminal confirmation
      upsertPendingIntent(
        { ...intent, serverNotFound: false, lastError: undefined },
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
    if (err instanceof ApiError && err.status === 404) {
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
      ...intent,
      status: 'result_unknown',
      lastError: formatApiError(apiErr),
    };
    upsertPendingIntent(updated, storage);
    return { state: 'unknown', intent: updated, error: apiErr };
  }
}
