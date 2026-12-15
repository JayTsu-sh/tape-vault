import React from 'react';
import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { LibraryProvider } from '@/context/LibraryContext';
import ResourcesPage from '../index';

const mockNavigate = jest.fn();

jest.mock('umi', () => ({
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

const clusterPayload = {
  id: 1,
  role: 'Leader',
  leader: 1,
  term: 9,
  applied_index: 128,
  default_library: 'LIB01',
  vips: [{ address: '10.0.0.10', token: 1, holder: { node: 1, round: 4 } }],
  libraries: [],
};

const librariesPayload = {
  version: 1,
  items: [
    {
      library_serial: 'LIB01',
      name: 'LIB01',
      model: '3573-TL',
      namespace: '11111111-1111-4111-8111-111111111111',
      owner_epoch: 5,
      num_of_drives: 2,
      num_of_volumes: 16,
      num_of_slots: 40,
      active_node: 1,
      executor_ready: true,
    },
    {
      library_serial: 'LIB02',
      name: 'LIB02',
      model: '3573-TL',
      namespace: '22222222-2222-4222-8222-222222222222',
      owner_epoch: 3,
      num_of_drives: 4,
      num_of_volumes: 32,
      num_of_slots: 80,
      active_node: 2,
      executor_ready: false,
    },
  ],
};

describe('ResourcesPage', () => {
  const originalFetch = global.fetch;

  beforeEach(() => {
    mockNavigate.mockReset();
  });

  afterEach(() => {
    global.fetch = originalFetch;
    jest.restoreAllMocks();
  });

  it('renders resource overview cards, physical libraries table, and quick-jump buttons without calling /cluster', async () => {
    const fetchMock = jest.fn(async (url: string) => {
      if (url === '/api/readyz') return jsonResponse(200, { ready: true, mode: 'fdb-owner-writable' });
      if (url === '/api/admin/libraries') return jsonResponse(200, librariesPayload);
      if (url === '/api/libraries/LIB01/admin/context') {
        return jsonResponse(200, {
          version: 1,
          library_serial: 'LIB01',
          namespace: '11111111-1111-4111-8111-111111111111',
          window: { first_retained: 1, accepting: 5 },
        });
      }
      if (url === '/api/libraries/LIB02/admin/context') {
        return jsonResponse(200, {
          version: 1,
          library_serial: 'LIB02',
          namespace: '22222222-2222-4222-8222-222222222222',
          window: { first_retained: 1, accepting: 3 },
        });
      }
      return jsonResponse(404, { error: 'not_found' });
    });
    global.fetch = fetchMock as unknown as typeof fetch;

    const user = userEvent.setup();
    render(
      <LibraryProvider>
        <ResourcesPage />
      </LibraryProvider>,
    );

    await waitFor(() => {
      expect(screen.getByText('物理带库统计')).toBeInTheDocument();
      expect(screen.getByText('驱动器与磁带汇总')).toBeInTheDocument();
      expect(screen.getByText('fdb-owner-writable')).toBeInTheDocument();
      const table = screen.getByRole('table');
      expect(within(table).getByText('LIB01')).toBeInTheDocument();
      expect(within(table).getByText('LIB02')).toBeInTheDocument();
    });

    expect(screen.queryByText('集群角色与共识')).not.toBeInTheDocument();
    expect(screen.queryByText('高可用 VIP')).not.toBeInTheDocument();
    expect(fetchMock).not.toHaveBeenCalledWith('/api/cluster', expect.anything());

    // Click top quick-jump to Tapes
    const quickJumpCard = screen.getByTestId('quick-jump-actions');
    await user.click(within(quickJumpCard).getByRole('button', { name: /磁带管理/ }));
    expect(mockNavigate).toHaveBeenCalledWith('/tapes');

    // Click row-level quick-jump for LIB02 -> 存储池
    const table = screen.getByRole('table');
    const lib02Row = within(table).getByText('LIB02').closest('tr');
    expect(lib02Row).not.toBeNull();
    await user.click(within(lib02Row as HTMLElement).getByRole('button', { name: '存储池' }));
    expect(mockNavigate).toHaveBeenCalledWith('/pools');
  });
});
