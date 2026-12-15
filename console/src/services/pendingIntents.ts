import { serializeCanonicalJson } from './canonicalJson';
import { ApiError, apiRequest } from './http';
import { isManagementTask, isTerminalTaskStatus } from './tasksApi';
import type { ManagementTask } from './tasksApi';

export const PENDING_INTENTS_STORAGE_KEY = 'tape-vault.pending-intents.v1';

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
  if (typeof window !== 'undefined' && window.localStorage) {
    return window.localStorage;
  }
  return null;
}

export function isUnknownOutcomeError(err: unknown): err is ApiError {
  if (!(err instanceof ApiError)) {
    return false;
  }
  return err.isNetworkError || err.status === 0 || err.status === 408 || err.status >= 500;
}

function formatApiErrorSummary(err: ApiError): string {
  if (err.detail && err.detail !== err.error) {
    return `${err.error}：${err.detail}`;
  }
  return err.error || `HTTP ${err.status}`;
}

export function loadPendingIntents(storage?: Storage): PendingIntent[] {
  const store = resolveStorage(storage);
  if (!store) {
    return [];
  }
  const raw = store.getItem(PENDING_INTENTS_STORAGE_KEY);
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

export function savePendingIntents(intents: PendingIntent[], storage?: Storage): void {
  const store = resolveStorage(storage);
  if (!store) {
    return;
  }
  if (intents.length === 0) {
    store.removeItem(PENDING_INTENTS_STORAGE_KEY);
  } else {
    store.setItem(PENDING_INTENTS_STORAGE_KEY, JSON.stringify(intents));
  }
}

export function upsertPendingIntent(intent: PendingIntent, storage?: Storage): PendingIntent[] {
  const current = loadPendingIntents(storage);
  const idx = current.findIndex((item) => item.operation === intent.operation);
  const next =
    idx >= 0
      ? [...current.slice(0, idx), intent, ...current.slice(idx + 1)]
      : [intent, ...current];
  savePendingIntents(next, storage);
  return next;
}

export function removePendingIntent(operation: string, storage?: Storage): PendingIntent[] {
  const current = loadPendingIntents(storage);
  const next = current.filter((item) => item.operation !== operation);
  savePendingIntents(next, storage);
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
        lastError: formatApiErrorSummary(err),
      };
      upsertPendingIntent(unknownIntent, storage);
      return {
        outcome: 'unknown',
        intent: unknownIntent,
        error: err,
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
  // Library Handoff: phase = releasing | loading (active) vs released | blocked | online | failed (terminal)
  if (typeof data.phase === 'string') {
    return data.phase === 'releasing' || data.phase === 'loading' ? 'active' : 'terminal';
  }
  // Pool creation receipt: status = queued | running (active) vs succeeded | blocked | failed | cancelled (terminal)
  if (typeof data.status === 'string') {
    return data.status === 'queued' || data.status === 'running' ? 'active' : 'terminal';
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
    // Server confirmed the operation exists -> remove from pending ledger
    removePendingIntent(intent.operation, storage);

    if (isManagementTask(data)) {
      if (isTerminalTaskStatus(data.status)) {
        return { state: 'terminal', task: data, data: data as unknown as Record<string, unknown> };
      }
      return { state: 'active', task: data, data: data as unknown as Record<string, unknown> };
    }

    const kindState = classifyNonTaskStatus(data);
    return { state: kindState, data };
  } catch (err) {
    if (err instanceof ApiError && err.status === 404) {
      const updated: PendingIntent = {
        ...intent,
        status: 'result_unknown',
        serverNotFound: true,
        lastError: formatApiErrorSummary(err),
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
      lastError: formatApiErrorSummary(apiErr),
    };
    upsertPendingIntent(updated, storage);
    return { state: 'unknown', intent: updated, error: apiErr };
  }
}
