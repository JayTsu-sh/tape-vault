import { serializeCanonicalJson } from './canonicalJson';

export interface ApiErrorInit {
  status: number;
  error: string;
  detail?: string;
  retryable?: boolean;
  rawBody: string;
  isNetworkError?: boolean;
  path?: string;
}

export class ApiError extends Error {
  public readonly status: number;
  public readonly error: string;
  public readonly detail?: string;
  public readonly retryable?: boolean;
  public readonly rawBody: string;
  public readonly isNetworkError: boolean;
  public readonly path?: string;

  constructor(init: ApiErrorInit) {
    const msg = init.detail ? `${init.error}: ${init.detail}` : init.error;
    super(msg);
    this.name = 'ApiError';
    this.status = init.status;
    this.error = init.error;
    this.detail = init.detail;
    this.retryable = init.retryable;
    this.rawBody = init.rawBody;
    this.isNetworkError = Boolean(init.isNetworkError);
    this.path = init.path;
    Object.setPrototypeOf(this, new.target.prototype);
  }
}

export function isNamespaceChangedError(err: unknown): boolean {
  if (!(err instanceof ApiError) || err.status !== 409) {
    return false;
  }
  return err.error === 'namespace_changed' || err.error.toLowerCase().includes('namespace');
}

export function isEpochChangedError(err: unknown): boolean {
  if (!(err instanceof ApiError) || err.status !== 409) {
    return false;
  }
  const combined = `${err.error} ${err.detail ?? ''}`.toLowerCase();
  return combined.includes('epoch') || combined.includes('管理请求代次已改变');
}

export function isContextStaleError(err: unknown): boolean {
  return isNamespaceChangedError(err) || isEpochChangedError(err);
}

export function formatApiError(err: unknown): string {
  if (err instanceof ApiError) {
    if (err.detail && err.detail !== err.error) {
      return `${err.error}：${err.detail}`;
    }
    return err.error || err.rawBody || `HTTP ${err.status}`;
  }
  return err instanceof Error ? err.message : String(err);
}

function isAbortError(err: unknown): boolean {
  if (err instanceof Error && err.name === 'AbortError') {
    return true;
  }
  return (
    typeof err === 'object' &&
    err !== null &&
    (err as { name?: unknown }).name === 'AbortError'
  );
}

export function isReadOnlyError(err: unknown): boolean {
  return err instanceof ApiError && err.status === 405;
}

export function isQueueFullError(err: unknown): boolean {
  return err instanceof ApiError && (err.status === 429 || err.error === 'queue_full');
}

export type ApiErrorListener = (error: ApiError) => void;

const errorListeners = new Set<ApiErrorListener>();

export function subscribeApiError(listener: ApiErrorListener): () => void {
  errorListeners.add(listener);
  return () => {
    errorListeners.delete(listener);
  };
}

function notifyErrorListeners(err: ApiError): void {
  errorListeners.forEach((listener) => {
    try {
      listener(err);
    } catch {
      // Listener errors must never mask the primary API error
    }
  });
}

export interface ApiRequestOptions {
  method?: 'GET' | 'POST' | 'PUT' | 'PATCH' | 'DELETE';
  namespace?: string;
  logicalLibrary?: string;
  body?: unknown;
  /** Pre-serialized canonical JSON string for exact idempotent replay. */
  rawBody?: string;
  headers?: Record<string, string>;
  signal?: AbortSignal;
  /** Skip notifying global error subscribers (e.g. for background probes). */
  silent?: boolean;
}

export interface ApiResponse<T> {
  status: number;
  data: T;
  rawBody: string;
}

const API_PREFIX = '/api';

function buildUrl(path: string): string {
  if (path.startsWith('http://') || path.startsWith('https://')) {
    return path;
  }
  const normalized = path.startsWith('/') ? path : `/${path}`;
  if (normalized === API_PREFIX || normalized.startsWith(`${API_PREFIX}/`)) {
    return normalized;
  }
  return `${API_PREFIX}${normalized}`;
}

function summarizeHtmlError(status: number, statusText: string, rawBody: string): string {
  const statusLabel = statusText ? `HTTP ${status} ${statusText}` : `HTTP ${status}`;
  if (status === 502 || status === 503 || status === 504) {
    return `后端 ltfsd 服务不可达（${statusLabel}），请检查 ltfsd 是否已启动及 LTFSD_UPSTREAM 上游配置`;
  }
  const titleMatch = rawBody.match(/<title[^>]*>([^<]+)<\/title>/i);
  if (titleMatch && titleMatch[1].trim()) {
    return titleMatch[1].trim();
  }
  return statusLabel;
}

function parseErrorPayload(
  status: number,
  statusText: string,
  rawBody: string,
  path: string,
): ApiError {
  if (rawBody) {
    try {
      const parsed = JSON.parse(rawBody) as Record<string, unknown>;
      if (parsed && typeof parsed === 'object') {
        const error =
          typeof parsed.error === 'string' && parsed.error.length > 0
            ? parsed.error
            : statusText || `HTTP ${status}`;
        const detail = typeof parsed.detail === 'string' ? parsed.detail : undefined;
        const retryable = typeof parsed.retryable === 'boolean' ? parsed.retryable : undefined;
        return new ApiError({
          status,
          error,
          detail,
          retryable,
          rawBody,
          path,
        });
      }
    } catch {
      // Fall through to raw text / HTML error
    }
  }
  const trimmed = rawBody.trimStart();
  const isHtml = trimmed.startsWith('<') && /<(?:!doctype|html|head|body|h1)\b/i.test(trimmed);
  return new ApiError({
    status,
    error: statusText || `HTTP ${status}`,
    detail: isHtml ? summarizeHtmlError(status, statusText, rawBody) : rawBody || undefined,
    rawBody,
    path,
  });
}

export async function apiRequest<T = unknown>(
  path: string,
  options: ApiRequestOptions = {},
): Promise<ApiResponse<T>> {
  const method = options.method ?? 'GET';
  const headers: Record<string, string> = {
    Accept: 'application/json',
    ...options.headers,
  };

  if (options.namespace) {
    headers['x-tapers-catalog-namespace'] = options.namespace;
  }
  if (options.logicalLibrary) {
    headers['x-tapers-logical-library'] = options.logicalLibrary;
  }

  let serializedBody: string | undefined;
  if (options.rawBody !== undefined) {
    serializedBody = options.rawBody;
    headers['Content-Type'] = 'application/json';
  } else if (options.body !== undefined) {
    serializedBody = serializeCanonicalJson(options.body);
    headers['Content-Type'] = 'application/json';
  }

  const url = buildUrl(path);

  let response: Response;
  let rawBody: string;
  try {
    response = await fetch(url, {
      method,
      headers,
      body: serializedBody,
      signal: options.signal,
    });
    rawBody = await response.text();
  } catch (err) {
    if (isAbortError(err)) {
      throw err;
    }
    const message = err instanceof Error ? err.message : String(err);
    const apiErr = new ApiError({
      status: 0,
      error: 'network_error',
      detail: message,
      retryable: true,
      rawBody: '',
      isNetworkError: true,
      path,
    });
    if (!options.silent) {
      notifyErrorListeners(apiErr);
    }
    throw apiErr;
  }

  if (!response.ok) {
    const apiErr = parseErrorPayload(response.status, response.statusText, rawBody, path);
    if (!options.silent) {
      notifyErrorListeners(apiErr);
    }
    throw apiErr;
  }

  let data: T;
  if (!rawBody) {
    data = undefined as T;
  } else {
    try {
      data = JSON.parse(rawBody) as T;
    } catch {
      data = rawBody as unknown as T;
    }
  }

  return {
    status: response.status,
    data,
    rawBody,
  };
}
