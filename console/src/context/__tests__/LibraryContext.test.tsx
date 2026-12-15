import React from 'react';
import { render, screen, waitFor, act } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { LibraryProvider, useLibraryContext } from '../LibraryContext';
import { apiRequest } from '@/services/http';

function jsonResponse(status: number, body: unknown) {
  const raw = JSON.stringify(body);
  return {
    ok: status >= 200 && status < 300,
    status,
    statusText: `HTTP ${status}`,
    headers: new Headers({ 'content-type': 'application/json' }),
    text: async () => raw,
  };
}

const clusterPayload = {
  id: 1,
  role: 'Leader',
  leader: 1,
  term: 5,
  applied_index: 42,
  default_library: 'LIB02',
  vips: [{ address: '10.0.0.10', token: 1, holder: { node: 1, round: 3 } }],
  libraries: [],
};

const librariesPayload = {
  version: 1,
  items: [
    { library_serial: 'LIB02', name: 'LIB02', num_of_drives: 4, num_of_volumes: 24 },
    { library_serial: 'LIB01', name: 'LIB01', num_of_drives: 2, num_of_volumes: 10 },
  ],
};

function ContextProbe() {
  const ctx = useLibraryContext();
  return (
    <div>
      <div data-testid="selected-library">{ctx.selectedLibrary ?? 'none'}</div>
      <div data-testid="namespace">{ctx.namespace ?? 'none'}</div>
      <div data-testid="epoch">{ctx.epoch ?? 'none'}</div>
      <div data-testid="ready">{String(ctx.ready)}</div>
      <div data-testid="ready-mode">{ctx.readyMode ?? 'none'}</div>
      <div data-testid="banner-type">{ctx.banner?.type ?? 'none'}</div>
      <div data-testid="banner-message">{ctx.banner?.message ?? ''}</div>
      <div data-testid="banner-detail">{ctx.banner?.detail ?? ''}</div>
      <div data-testid="context-error">{ctx.error ?? 'none'}</div>
      <button type="button" onClick={() => ctx.selectLibrary('LIB01')}>
        Switch to LIB01
      </button>
    </div>
  );
}

describe('LibraryContext', () => {
  const originalFetch = global.fetch;

  afterEach(() => {
    global.fetch = originalFetch;
    jest.restoreAllMocks();
  });

  it('loads readyz and libraries without calling /cluster, selects first library, and loads its context', async () => {
    const fetchMock = jest.fn(async (url: string) => {
      if (url === '/api/cluster') return jsonResponse(200, clusterPayload);
      if (url === '/api/readyz') return jsonResponse(200, { ready: true, mode: 'fdb-owner-writable' });
      if (url === '/api/admin/libraries') return jsonResponse(200, librariesPayload);
      if (url === '/api/libraries/LIB02/admin/context') {
        return jsonResponse(200, {
          version: 1,
          library_serial: 'LIB02',
          namespace: '22222222-2222-4222-8222-222222222222',
          window: { first_retained: 1, accepting: 7 },
        });
      }
      if (url === '/api/libraries/LIB01/admin/context') {
        return jsonResponse(200, {
          version: 1,
          library_serial: 'LIB01',
          namespace: '11111111-1111-4111-8111-111111111111',
          window: { first_retained: 1, accepting: 3 },
        });
      }
      return jsonResponse(404, { error: 'not_found' });
    });
    global.fetch = fetchMock as unknown as typeof fetch;

    const user = userEvent.setup();
    render(
      <LibraryProvider>
        <ContextProbe />
      </LibraryProvider>,
    );

    await waitFor(() => {
      expect(screen.getByTestId('selected-library')).toHaveTextContent('LIB02');
      expect(screen.getByTestId('namespace')).toHaveTextContent(
        '22222222-2222-4222-8222-222222222222',
      );
      expect(screen.getByTestId('epoch')).toHaveTextContent('7');
      expect(screen.getByTestId('ready')).toHaveTextContent('true');
      expect(screen.getByTestId('banner-type')).toHaveTextContent('none');
    });

    expect(fetchMock).not.toHaveBeenCalledWith('/api/cluster', expect.anything());

    await user.click(screen.getByRole('button', { name: 'Switch to LIB01' }));

    await waitFor(() => {
      expect(screen.getByTestId('selected-library')).toHaveTextContent('LIB01');
      expect(screen.getByTestId('namespace')).toHaveTextContent(
        '11111111-1111-4111-8111-111111111111',
      );
      expect(screen.getByTestId('epoch')).toHaveTextContent('3');
    });
  });

  it('shows degraded banner with verbatim backend error when /readyz returns 503', async () => {
    const fetchMock = jest.fn(async (url: string) => {
      if (url === '/api/cluster') return jsonResponse(200, clusterPayload);
      if (url === '/api/readyz') {
        return jsonResponse(503, { error: '当前没有就绪的驱动器执行器' });
      }
      if (url === '/api/admin/libraries') return jsonResponse(200, librariesPayload);
      if (url === '/api/libraries/LIB02/admin/context') {
        return jsonResponse(200, {
          version: 1,
          library_serial: 'LIB02',
          namespace: '22222222-2222-4222-8222-222222222222',
          window: { first_retained: 1, accepting: 7 },
        });
      }
      return jsonResponse(404, { error: 'not_found' });
    });
    global.fetch = fetchMock as unknown as typeof fetch;

    render(
      <LibraryProvider>
        <ContextProbe />
      </LibraryProvider>,
    );

    await waitFor(() => {
      expect(screen.getByTestId('ready')).toHaveTextContent('false');
      expect(screen.getByTestId('banner-type')).toHaveTextContent('degraded');
      expect(screen.getByTestId('banner-detail')).toHaveTextContent('当前没有就绪的驱动器执行器');
    });
  });

  it('refreshes library context and shows warning banner on 409 namespace_changed, and shows read-only banner on 405', async () => {
    let contextCallCount = 0;
    const fetchMock = jest.fn(async (url: string) => {
      if (url === '/api/cluster') return jsonResponse(200, clusterPayload);
      if (url === '/api/readyz') return jsonResponse(200, { ready: true, mode: 'fdb-owner-writable' });
      if (url === '/api/admin/libraries') return jsonResponse(200, librariesPayload);
      if (url === '/api/libraries/LIB02/admin/context') {
        contextCallCount += 1;
        return jsonResponse(200, {
          version: 1,
          library_serial: 'LIB02',
          namespace:
            contextCallCount === 1
              ? '22222222-2222-4222-8222-222222222222'
              : '99999999-9999-4999-8999-999999999999',
          window: { first_retained: 1, accepting: contextCallCount === 1 ? 7 : 8 },
        });
      }
      if (url === '/api/libraries/LIB02/admin/pools') {
        return jsonResponse(409, {
          error: 'namespace_changed',
          detail: '目录命名空间缺失、重复或已改变；请核对原请求',
        });
      }
      if (url === '/api/libraries/LIB02/admin/requests') {
        return jsonResponse(405, {
          error: 'read_only',
          detail: '当前节点为只读模式',
        });
      }
      return jsonResponse(404, { error: 'not_found' });
    });
    global.fetch = fetchMock as unknown as typeof fetch;

    render(
      <LibraryProvider>
        <ContextProbe />
      </LibraryProvider>,
    );

    await waitFor(() => {
      expect(screen.getByTestId('namespace')).toHaveTextContent(
        '22222222-2222-4222-8222-222222222222',
      );
    });

    // Trigger 409 namespace_changed through shared http seam
    await act(async () => {
      await apiRequest('/libraries/LIB02/admin/pools', {
        namespace: '22222222-2222-4222-8222-222222222222',
      }).catch(() => {});
    });

    await waitFor(() => {
      expect(screen.getByTestId('namespace')).toHaveTextContent(
        '99999999-9999-4999-8999-999999999999',
      );
      expect(screen.getByTestId('epoch')).toHaveTextContent('8');
      expect(screen.getByTestId('banner-type')).toHaveTextContent('namespace_changed');
      expect(screen.getByTestId('banner-detail')).toHaveTextContent(
        '目录命名空间缺失、重复或已改变；请核对原请求',
      );
    });

    // Trigger 405 read_only through shared http seam
    await act(async () => {
      await apiRequest('/libraries/LIB02/admin/requests', {
        method: 'POST',
        body: { a: 1 },
      }).catch(() => {});
    });

    await waitFor(() => {
      expect(screen.getByTestId('banner-type')).toHaveTextContent('read_only');
      expect(screen.getByTestId('banner-detail')).toHaveTextContent('read_only');
    });
  });

  it('initializes ready to null before /readyz settles, captures /admin/libraries failure into error, and refreshes context on 409 epoch conflict', async () => {
    let resolveReadyz!: (val: unknown) => void;
    let contextCalls = 0;

    global.fetch = jest.fn(async (url: string) => {
      if (url === '/api/readyz') {
        return new Promise((resolve) => {
          resolveReadyz = resolve;
        });
      }
      if (url === '/api/admin/libraries') {
        return jsonResponse(500, { error: 'libraries_unavailable', detail: '带库列表读取失败' });
      }
      if (url === '/api/libraries/LIB01/admin/context') {
        contextCalls += 1;
        return jsonResponse(200, {
          version: 1,
          library_serial: 'LIB01',
          namespace: '11111111-1111-4111-8111-111111111111',
          window: { first_retained: 1, accepting: contextCalls === 1 ? 7 : 9 },
        });
      }
      if (url === '/api/libraries/LIB01/admin/requests') {
        return jsonResponse(409, {
          error: '管理请求代次已改变',
          detail: 'epoch 7 is stale',
        });
      }
      return jsonResponse(404, { error: 'not_found' });
    }) as unknown as typeof fetch;

    const user = userEvent.setup();
    render(
      <LibraryProvider>
        <ContextProbe />
      </LibraryProvider>,
    );

    // Before /readyz resolves, ready MUST be null (loading), not optimistic true
    expect(screen.getByTestId('ready')).toHaveTextContent('null');

    await act(async () => {
      resolveReadyz(jsonResponse(200, { ready: true, mode: 'fdb-owner-writable' }));
    });

    await waitFor(() => {
      expect(screen.getByTestId('ready')).toHaveTextContent('true');
      expect(screen.getByTestId('context-error')).toHaveTextContent('带库列表读取失败');
    });

    // Select LIB01 manually to load context epoch 7, then trigger 409 epoch conflict -> refreshes to epoch 9
    await user.click(screen.getByRole('button', { name: 'Switch to LIB01' }));

    await waitFor(() => {
      expect(screen.getByTestId('epoch')).toHaveTextContent('7');
    });

    await act(async () => {
      await apiRequest('/libraries/LIB01/admin/requests', {
        method: 'POST',
        body: { a: 1 },
      }).catch(() => {});
    });

    await waitFor(() => {
      expect(screen.getByTestId('epoch')).toHaveTextContent('9');
      expect(screen.getByTestId('banner-type')).toHaveTextContent('namespace_changed');
      expect(screen.getByTestId('banner-message')).toHaveTextContent('管理请求代次已变化');
    });
  });
});
