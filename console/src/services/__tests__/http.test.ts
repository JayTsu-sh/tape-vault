import {
  ApiError,
  apiRequest,
  formatApiError,
  formatUserFacingError,
  isContextStaleError,
  isEpochChangedError,
  isNamespaceChangedError,
  isQueueFullError,
  isReadOnlyError,
  subscribeApiError,
} from '../http';

function mockFetchResponse(status: number, body: unknown, headers?: Record<string, string>) {
  const raw = typeof body === 'string' ? body : JSON.stringify(body);
  return jest.fn().mockResolvedValue({
    ok: status >= 200 && status < 300,
    status,
    statusText: `HTTP ${status}`,
    headers: new Headers({ 'content-type': 'application/json', ...headers }),
    text: async () => raw,
  });
}

describe('http transport layer', () => {
  const originalFetch = global.fetch;

  afterEach(() => {
    global.fetch = originalFetch;
    jest.restoreAllMocks();
  });

  it('allows queries but never sends mutations from a read-only console', async () => {
    const mode = document.createElement('meta');
    mode.name = 'tape-vault-mode';
    mode.content = 'read-only';
    document.head.appendChild(mode);
    const fetchMock = mockFetchResponse(200, { items: [] });
    global.fetch = fetchMock as unknown as typeof fetch;
    try {
      await apiRequest('/admin/libraries');
      for (const method of ['POST', 'PATCH', 'PUT', 'DELETE'] as const) {
        await expect(apiRequest('/libraries/LIB01/admin/pools', { method })).rejects.toMatchObject({
          status: 405,
          error: 'read_only',
        });
      }
      expect(fetchMock).toHaveBeenCalledTimes(1);
    } finally {
      mode.remove();
    }
  });

  it('prefixes paths with /api and injects namespace and logical library headers', async () => {
    const fetchMock = mockFetchResponse(200, { items: [], next: null });
    global.fetch = fetchMock as unknown as typeof fetch;

    const result = await apiRequest<{ items: unknown[]; next: string | null }>(
      '/libraries/LIB01/admin/pools',
      {
        namespace: '11111111-1111-4111-8111-111111111111',
        logicalLibrary: '22222222-2222-4222-8222-222222222222',
      },
    );

    expect(result.data).toEqual({ items: [], next: null });
    expect(result.status).toBe(200);
    expect(fetchMock).toHaveBeenCalledTimes(1);
    const [url, init] = fetchMock.mock.calls[0];
    expect(url).toBe('/api/libraries/LIB01/admin/pools');
    expect(init.method).toBe('GET');
    expect(init.headers['x-tapers-catalog-namespace']).toBe(
      '11111111-1111-4111-8111-111111111111',
    );
    expect(init.headers['x-tapers-logical-library']).toBe(
      '22222222-2222-4222-8222-222222222222',
    );
  });

  it('serializes JSON request bodies as deterministic canonical JSON', async () => {
    const fetchMock = mockFetchResponse(202, { status: 'queued' });
    global.fetch = fetchMock as unknown as typeof fetch;

    await apiRequest('/libraries/LIB01/admin/library/rescan', {
      method: 'POST',
      namespace: '11111111-1111-4111-8111-111111111111',
      body: {
        version: 1,
        library: 'LIB01',
        epoch: 2,
        namespace: '11111111-1111-4111-8111-111111111111',
        operation: '550e8400-e29b-41d4-a716-446655440000',
        change: { kind: 'library-rescan' },
      },
    });

    const [, init] = fetchMock.mock.calls[0];
    expect(init.method).toBe('POST');
    expect(init.headers['Content-Type']).toBe('application/json');
    expect(init.body).toBe(
      '{"change":{"kind":"library-rescan"},"epoch":2,"library":"LIB01","namespace":"11111111-1111-4111-8111-111111111111","operation":"550e8400-e29b-41d4-a716-446655440000","version":1}',
    );
  });

  it('normalizes 409 namespace_changed errors and detects them via isNamespaceChangedError', async () => {
    const payload = {
      error: 'namespace_changed',
      detail: '目录命名空间缺失、重复或已改变；请核对原请求',
      retryable: false,
    };
    global.fetch = mockFetchResponse(409, payload) as unknown as typeof fetch;

    let caught: unknown;
    try {
      await apiRequest('/libraries/LIB01/admin/pools', {
        namespace: '11111111-1111-4111-8111-111111111111',
      });
    } catch (err) {
      caught = err;
    }

    expect(caught).toBeInstanceOf(ApiError);
    const apiErr = caught as ApiError;
    expect(apiErr.status).toBe(409);
    expect(apiErr.error).toBe('namespace_changed');
    expect(apiErr.detail).toBe('目录命名空间缺失、重复或已改变；请核对原请求');
    expect(apiErr.retryable).toBe(false);
    expect(apiErr.rawBody).toBe(JSON.stringify(payload));
    expect(isNamespaceChangedError(apiErr)).toBe(true);
    expect(isReadOnlyError(apiErr)).toBe(false);
    expect(isQueueFullError(apiErr)).toBe(false);
  });

  it('recognizes management::header_scope 409 Chinese namespace error as namespace changed', async () => {
    global.fetch = mockFetchResponse(409, {
      error: '请求 namespace 缺失、重复或已改变',
    }) as unknown as typeof fetch;

    let caught: unknown;
    try {
      await apiRequest('/libraries/LIB01/admin/requests', { method: 'POST', body: { a: 1 } });
    } catch (err) {
      caught = err;
    }
    expect(isNamespaceChangedError(caught)).toBe(true);
  });

  it('recognizes 405 read-only and 429 queue_full errors', async () => {
    global.fetch = mockFetchResponse(405, {
      error: 'read_only',
    }) as unknown as typeof fetch;

    let err405: unknown;
    try {
      await apiRequest('/libraries/LIB01/admin/requests', { method: 'POST', body: { a: 1 } });
    } catch (err) {
      err405 = err;
    }
    expect(isReadOnlyError(err405)).toBe(true);
    expect((err405 as ApiError).error).toBe('read_only');

    global.fetch = mockFetchResponse(429, {
      error: 'queue_full',
      detail: '管理任务队列已满',
      retryable: true,
    }) as unknown as typeof fetch;

    let err429: unknown;
    try {
      await apiRequest('/libraries/LIB01/admin/requests', { method: 'POST', body: { a: 1 } });
    } catch (err) {
      err429 = err;
    }
    expect(isQueueFullError(err429)).toBe(true);
    expect((err429 as ApiError).retryable).toBe(true);
  });

  it('wraps network failures as ApiError with isNetworkError=true', async () => {
    global.fetch = jest.fn().mockRejectedValue(new TypeError('Failed to fetch'));

    let caught: unknown;
    try {
      await apiRequest('/cluster');
    } catch (err) {
      caught = err;
    }

    expect(caught).toBeInstanceOf(ApiError);
    const apiErr = caught as ApiError;
    expect(apiErr.status).toBe(0);
    expect(apiErr.isNetworkError).toBe(true);
    expect(apiErr.detail).toContain('Failed to fetch');
  });

  it('wraps mid-body response.text() stream failures as ApiError with isNetworkError=true', async () => {
    global.fetch = jest.fn().mockResolvedValue({
      ok: true,
      status: 202,
      statusText: 'Accepted',
      headers: new Headers({ 'content-type': 'application/json' }),
      text: async () => {
        throw new TypeError('body stream interrupted');
      },
    }) as unknown as typeof fetch;

    let caught: unknown;
    try {
      await apiRequest('/libraries/LIB01/admin/requests', { method: 'POST', body: { a: 1 } });
    } catch (err) {
      caught = err;
    }

    expect(caught).toBeInstanceOf(ApiError);
    expect((caught as ApiError).isNetworkError).toBe(true);
    expect((caught as ApiError).status).toBe(0);
    expect((caught as ApiError).detail).toContain('body stream interrupted');
  });

  it('rethrows AbortError directly without wrapping as network_error or notifying error listeners', async () => {
    const abortErr = new Error('The operation was aborted');
    abortErr.name = 'AbortError';
    global.fetch = jest.fn().mockRejectedValue(abortErr);

    const listener = jest.fn();
    const unsub = subscribeApiError(listener);
    try {
      let caught: unknown;
      try {
        await apiRequest('/cluster');
      } catch (err) {
        caught = err;
      }
      expect(caught).toBe(abortErr);
      expect(caught).not.toBeInstanceOf(ApiError);
      expect(listener).not.toHaveBeenCalled();
    } finally {
      unsub();
    }
  });

  it('detects 409 epoch conflicts via isEpochChangedError and isContextStaleError, and formats errors via formatApiError', async () => {
    const epochErr = new ApiError({
      status: 409,
      error: '管理请求代次已改变',
      detail: 'expected epoch 5, got 4',
      rawBody: '',
    });
    expect(isEpochChangedError(epochErr)).toBe(true);
    expect(isContextStaleError(epochErr)).toBe(true);
    expect(isNamespaceChangedError(epochErr)).toBe(false);
    expect(formatApiError(epochErr)).toBe('管理请求代次已改变：expected epoch 5, got 4');
    expect(formatApiError(new Error('plain failure'))).toBe('plain failure');
  });

  it('summarizes Nginx HTML 502 Bad Gateway pages cleanly without exposing raw HTML', async () => {
    const nginxHtml =
      '<html><head><title>502 Bad Gateway</title></head><body><center><h1>502 Bad Gateway</h1></center></body></html>';
    global.fetch = jest.fn().mockResolvedValue({
      ok: false,
      status: 502,
      statusText: 'Bad Gateway',
      text: async () => nginxHtml,
    });

    await expect(apiRequest('/readyz')).rejects.toMatchObject({
      status: 502,
      error: 'Bad Gateway',
      detail: expect.stringContaining('后端 ltfsd 服务不可达（HTTP 502 Bad Gateway）'),
      rawBody: nginxHtml,
    });
  });

  it('sanitizes internal topology jargon and raw HTML in formatUserFacingError (AC01)', () => {
    const fdbErr = new ApiError({
      status: 500,
      error: 'fdb_unavailable',
      detail: 'FDB Leader VIP owner_epoch=7 node 2 cluster raft lost',
      rawBody: '',
    });
    const sanitized = formatUserFacingError(fdbErr);
    expect(sanitized).not.toMatch(/fdb|raft|leader|vip|owner_epoch|node|cluster/i);
    expect(sanitized).toBe('服务处理请求时发生异常，请稍后重试');

    const htmlErr = new ApiError({
      status: 502,
      error: 'Bad Gateway',
      detail: '<html><title>502 Bad Gateway</title></html>',
      rawBody: '<html><title>502 Bad Gateway</title></html>',
    });
    expect(formatUserFacingError(htmlErr)).toBe('服务暂时不可用，请稍后刷新重试');

    const domainErr = new ApiError({
      status: 400,
      error: 'invalid_request',
      detail: '目标存储槽已被占用',
      rawBody: '',
    });
    expect(formatUserFacingError(domainErr)).toBe('目标存储槽已被占用');
  });
});
