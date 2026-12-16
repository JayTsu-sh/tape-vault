import React from 'react';
import { render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import ConsoleLayout from '../index';

const mockNavigate = jest.fn();

jest.mock('umi', () => ({
  Outlet: () => <div data-testid="outlet-content">Outlet Content</div>,
  useNavigate: () => mockNavigate,
  useLocation: () => ({ pathname: '/overview' }),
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

  it('renders 4 top-level menus, 8 main pages, ALL_LIBRARIES default selector, and zero forbidden elements (AC01)', async () => {
    global.fetch = jest.fn(async (url: string) => {
      if (url === '/api/admin/libraries') {
        return jsonResponse(200, {
          version: 1,
          items: [
            { library_serial: 'LIB01', name: '库 A', num_of_drives: 2 },
            { library_serial: 'LIB02', name: '库 B', num_of_drives: 4 },
          ],
        });
      }
      return jsonResponse(404, { error: 'not_found' });
    }) as unknown as typeof fetch;

    const user = userEvent.setup();
    render(<ConsoleLayout />);

    // Brand title & initial ALL_LIBRARIES scope
    expect(screen.getByText('Tape Vault 磁带库管理平台')).toBeInTheDocument();
    await waitFor(() => {
      expect(screen.getByText('全部物理带库')).toBeInTheDocument();
    });

    // 4 top-level menus & 8 main pages
    expect(screen.getByText('首页概览')).toBeInTheDocument();
    expect(screen.getByText('带库管理')).toBeInTheDocument();
    expect(screen.getByText('物理带库')).toBeInTheDocument();
    expect(screen.getByText('逻辑带库')).toBeInTheDocument();
    expect(screen.getByText('驱动器')).toBeInTheDocument();
    expect(screen.getByText('进出口管理')).toBeInTheDocument();
    expect(screen.getByText('介质管理')).toBeInTheDocument();
    expect(screen.getByText('磁带')).toBeInTheDocument();
    expect(screen.getByText('磁带池')).toBeInTheDocument();
    expect(screen.getByText('任务中心')).toBeInTheDocument();
    expect(screen.getByTestId('outlet-content')).toBeInTheDocument();

    // Forbidden elements must NOT exist
    expect(screen.queryByText(/集群|节点|Leader|VIP|FDB|系统管理|告警|代次/)).not.toBeInTheDocument();

    await user.click(screen.getByText('磁带池'));
    expect(mockNavigate).toHaveBeenCalledWith('/pools');
  });
});
