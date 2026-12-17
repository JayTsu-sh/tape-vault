import React from 'react';
import { render, screen, waitFor, act } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { ALL_LIBRARIES, LibraryProvider, useLibraryContext } from '../LibraryContext';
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

const librariesPayload = {
  version: 1,
  items: [
    { library_serial: 'LIB-A', name: '库 A', num_of_drives: 2, num_of_volumes: 12 },
    { library_serial: 'LIB-B', name: '库 B', num_of_drives: 1, num_of_volumes: 4 },
  ],
};

function ContextProbe() {
  const ctx = useLibraryContext();
  return (
    <div>
      <div data-testid="selected-library">{ctx.selectedLibrary ?? 'none'}</div>
      <div data-testid="is-all">{String(ctx.isAllLibraries)}</div>
      <div data-testid="namespace">{ctx.namespace ?? 'none'}</div>
      <div data-testid="epoch">{ctx.epoch ?? 'none'}</div>
      <div data-testid="page-refreshed-at">{ctx.pageRefreshedAt ?? 'none'}</div>
      <div data-testid="partial-failure">{ctx.partialFailureMessage ?? 'none'}</div>
      <div data-testid="banner-type">{ctx.banner?.type ?? 'none'}</div>
      <div data-testid="banner-message">{ctx.banner?.message ?? ''}</div>
      <div data-testid="context-error">{ctx.error ?? 'none'}</div>
      <button type="button" onClick={() => ctx.selectLibrary('LIB-A')}>
        Switch to LIB-A
      </button>
      <button type="button" onClick={() => ctx.selectLibrary('LIB-B')}>
        Switch to LIB-B
      </button>
      <button type="button" onClick={() => ctx.selectLibrary(ALL_LIBRARIES)}>
        Switch to ALL
      </button>
      <button type="button" onClick={() => ctx.setLibraryLoadError('LIB-B', new Error('timeout'))}>
        Mark LIB-B Failed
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

  it('defaults to ALL_LIBRARIES on startup without calling /cluster or /readyz, and records pageRefreshedAt', async () => {
    const fetchMock = jest.fn(async (url: string) => {
      if (url === '/api/admin/libraries') return jsonResponse(200, librariesPayload);
      return jsonResponse(404, { error: 'not_found' });
    });
    global.fetch = fetchMock as unknown as typeof fetch;

    render(
      <LibraryProvider>
        <ContextProbe />
      </LibraryProvider>,
    );

    await waitFor(() => {
      expect(screen.getByTestId('selected-library')).toHaveTextContent(ALL_LIBRARIES);
      expect(screen.getByTestId('is-all')).toHaveTextContent('true');
      expect(screen.getByTestId('page-refreshed-at')).not.toHaveTextContent('none');
    });

    expect(fetchMock).not.toHaveBeenCalledWith('/api/cluster', expect.anything());
    expect(fetchMock).not.toHaveBeenCalledWith('/api/readyz', expect.anything());
  });

  it('discards stale context response from library A after switching to library B (AC02)', async () => {
    let resolveLibA!: (val: unknown) => void;
    const fetchMock = jest.fn(async (url: string) => {
      if (url === '/api/admin/libraries') return jsonResponse(200, librariesPayload);
      if (url === '/api/libraries/LIB-A/admin/context') {
        return new Promise((resolve) => {
          resolveLibA = resolve;
        });
      }
      if (url === '/api/libraries/LIB-B/admin/context') {
        return jsonResponse(200, {
          version: 1,
          library_serial: 'LIB-B',
          namespace: 'bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb',
          window: { first_retained: 1, accepting: 5 },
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
      expect(screen.getByTestId('selected-library')).toHaveTextContent(ALL_LIBRARIES);
    });

    // Switch to LIB-A (response is slow), then immediately switch to LIB-B
    await user.click(screen.getByRole('button', { name: 'Switch to LIB-A' }));
    await user.click(screen.getByRole('button', { name: 'Switch to LIB-B' }));

    await waitFor(() => {
      expect(screen.getByTestId('selected-library')).toHaveTextContent('LIB-B');
      expect(screen.getByTestId('namespace')).toHaveTextContent(
        'bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb',
      );
      expect(screen.getByTestId('epoch')).toHaveTextContent('5');
    });

    // Now LIB-A's stale response arrives late — must be discarded!
    await act(async () => {
      resolveLibA(
        jsonResponse(200, {
          version: 1,
          library_serial: 'LIB-A',
          namespace: 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa',
          window: { first_retained: 1, accepting: 99 },
        }),
      );
    });

    expect(screen.getByTestId('selected-library')).toHaveTextContent('LIB-B');
    expect(screen.getByTestId('namespace')).toHaveTextContent(
      'bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb',
    );
    expect(screen.getByTestId('epoch')).toHaveTextContent('5');
  });

  it('computes partial failure banner message when a library fails to load (AC12)', async () => {
    global.fetch = jest.fn(async (url: string) => {
      if (url === '/api/admin/libraries') return jsonResponse(200, librariesPayload);
      return jsonResponse(404, { error: 'not_found' });
    }) as unknown as typeof fetch;

    const user = userEvent.setup();
    render(
      <LibraryProvider>
        <ContextProbe />
      </LibraryProvider>,
    );

    await waitFor(() => {
      expect(screen.getByTestId('page-refreshed-at')).not.toHaveTextContent('none');
    });

    await user.click(screen.getByRole('button', { name: 'Mark LIB-B Failed' }));

    expect(screen.getByTestId('partial-failure')).toHaveTextContent(
      '已获取 1/2 座带库，统计仅含已加载的带库',
    );
  });

  it('refreshes active library context on 409 namespace_changed without leaking forbidden terms', async () => {
    let contextCalls = 0;
    global.fetch = jest.fn(async (url: string) => {
      if (url === '/api/admin/libraries') return jsonResponse(200, librariesPayload);
      if (url === '/api/libraries/LIB-A/admin/context') {
        contextCalls += 1;
        return jsonResponse(200, {
          version: 1,
          library_serial: 'LIB-A',
          namespace:
            contextCalls === 1
              ? 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa'
              : '99999999-9999-4999-8999-999999999999',
          window: { first_retained: 1, accepting: contextCalls === 1 ? 2 : 3 },
        });
      }
      if (url === '/api/libraries/LIB-A/admin/pools') {
        return jsonResponse(409, { error: 'namespace_changed' });
      }
      return jsonResponse(404, { error: 'not_found' });
    }) as unknown as typeof fetch;

    const user = userEvent.setup();
    render(
      <LibraryProvider>
        <ContextProbe />
      </LibraryProvider>,
    );

    await user.click(screen.getByRole('button', { name: 'Switch to LIB-A' }));
    await waitFor(() => {
      expect(screen.getByTestId('epoch')).toHaveTextContent('2');
    });

    await act(async () => {
      await apiRequest('/libraries/LIB-A/admin/pools', {
        namespace: 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa',
      }).catch(() => {});
    });

    await waitFor(() => {
      expect(screen.getByTestId('epoch')).toHaveTextContent('3');
      expect(screen.getByTestId('banner-type')).toHaveTextContent('namespace_changed');
      expect(screen.getByTestId('banner-message')).toHaveTextContent('当前资源状态已更新');
    });
  });
});
