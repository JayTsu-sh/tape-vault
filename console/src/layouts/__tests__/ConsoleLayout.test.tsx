import React from 'react';
import { render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import ConsoleLayout from '../index';

const mockNavigate = jest.fn();

jest.mock('umi', () => ({
  Outlet: () => <div data-testid="outlet-content">Outlet Content</div>,
  useNavigate: () => mockNavigate,
  useLocation: () => ({ pathname: '/resources' }),
}));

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

describe('ConsoleLayout', () => {
  const originalFetch = global.fetch;

  beforeEach(() => {
    mockNavigate.mockReset();
  });

  afterEach(() => {
    global.fetch = originalFetch;
    jest.restoreAllMocks();
  });

  it('renders 7 navigation routes, library switcher, and global degraded banner on 503 readyz', async () => {
    global.fetch = jest.fn(async (url: string) => {
      if (url === '/api/cluster') {
        return jsonResponse(200, {
          id: 1,
          role: 'Leader',
          leader: 1,
          term: 2,
          applied_index: 10,
          default_library: 'LIB01',
          vips: [],
          libraries: [],
        });
      }
      if (url === '/api/readyz') {
        return jsonResponse(503, { error: '带库处于交还状态，暂不可写' });
      }
      if (url === '/api/admin/libraries') {
        return jsonResponse(200, {
          version: 1,
          items: [
            { library_serial: 'LIB01', name: 'LIB01', num_of_drives: 2 },
            { library_serial: 'LIB02', name: 'LIB02', num_of_drives: 4 },
          ],
        });
      }
      if (url === '/api/libraries/LIB01/admin/context') {
        return jsonResponse(200, {
          version: 1,
          library_serial: 'LIB01',
          namespace: '11111111-1111-4111-8111-111111111111',
          window: { first_retained: 1, accepting: 2 },
        });
      }
      return jsonResponse(404, { error: 'not_found' });
    }) as unknown as typeof fetch;

    const user = userEvent.setup();
    render(<ConsoleLayout />);

    expect(screen.getByText('Tape Vault 磁带库管理控制台')).toBeInTheDocument();
    expect(screen.getByText('资源总览')).toBeInTheDocument();
    expect(screen.getByText('物理带库')).toBeInTheDocument();
    expect(screen.getByText('逻辑带库')).toBeInTheDocument();
    expect(screen.getByText('驱动器')).toBeInTheDocument();
    expect(screen.queryByText('集群管理')).not.toBeInTheDocument();
    expect(screen.getByText('存储池')).toBeInTheDocument();
    expect(screen.getByText('磁带管理')).toBeInTheDocument();
    expect(screen.getByText('管理任务')).toBeInTheDocument();
    expect(screen.getByTestId('outlet-content')).toBeInTheDocument();

    await waitFor(() => {
      expect(screen.getByRole('alert')).toHaveTextContent('带库处于交还状态，暂不可写');
    });

    await user.click(screen.getByText('存储池'));
    expect(mockNavigate).toHaveBeenCalledWith('/pools');
  });
});
