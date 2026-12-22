import React from 'react';
import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { LibraryProvider, useLibraryContext } from '@/context/LibraryContext';
import DrivesPage from '../index';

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

const NS_A = '11111111-1111-4111-8111-111111111111';
const NS_B = '22222222-2222-4222-8222-222222222222';
const LL_A1 = '33333333-3333-4333-8333-333333333333';

const LibrarySwitcher: React.FC = () => {
  const { selectLibrary } = useLibraryContext();
  return (
    <div>
      <button type="button" onClick={() => selectLibrary('LIB-A')}>
        switch-to-LIB-A
      </button>
      <button type="button" onClick={() => selectLibrary('LIB-B')}>
        switch-to-LIB-B
      </button>
    </div>
  );
};

function renderPage(onNavigate?: (path: string) => void) {
  return render(
    <LibraryProvider onNavigate={onNavigate}>
      <LibrarySwitcher />
      <DrivesPage />
    </LibraryProvider>,
  );
}

describe('DrivesPage (P04 read-only)', () => {
  const originalFetch = global.fetch;

  afterEach(() => {
    global.fetch = originalFetch;
    jest.restoreAllMocks();
  });

  it('keeps library-reported drive identities separate from unavailable runtime status', async () => {
    global.fetch = jest.fn(async (url: string) => {
      if (url === '/api/admin/libraries') {
        return jsonResponse(200, {
          items: [{ library_serial: 'LIB-A', namespace: NS_A, drive_serials: ['D01', 'D02'] }],
        });
      }
      if (url.endsWith('/context')) return jsonResponse(200, { library_serial: 'LIB-A', namespace: NS_A });
      if (url.endsWith('/logical-libraries')) return jsonResponse(200, { items: [] });
      return jsonResponse(503, { error: 'busy' });
    }) as unknown as typeof fetch;
    renderPage();
    expect(await screen.findByText(/LIB-A.*D01、D02/)).toBeInTheDocument();
    expect(screen.getByText('驱动器实时状态暂不可用')).toBeInTheDocument();
    expect(screen.queryByText('暂无驱动器记录')).not.toBeInTheDocument();
    expect(screen.queryByText('就绪')).not.toBeInTheDocument();
  });

  it('renders strictly read-only drives across ALL_LIBRARIES, hides node/owner/policy controls, and handles inventory-only/runtime-only/handoff responses (AC01, AC06)', async () => {
    const navigated: string[] = [];

    global.fetch = jest.fn(async (url: string) => {
      if (url === '/api/admin/libraries') {
        return jsonResponse(200, {
          version: 1,
          items: [
            { library_serial: 'LIB-A', name: '库 A', num_of_drives: 3 },
            { library_serial: 'LIB-B', name: '库 B', num_of_drives: 1 },
          ],
        });
      }
      if (url === '/api/libraries/LIB-A/admin/context') {
        return jsonResponse(200, {
          version: 1,
          library_serial: 'LIB-A',
          namespace: NS_A,
          window: { first_retained: 1, accepting: 3 },
        });
      }
      if (url === '/api/libraries/LIB-B/admin/context') {
        return jsonResponse(200, {
          version: 1,
          library_serial: 'LIB-B',
          namespace: NS_B,
          window: { first_retained: 1, accepting: 2 },
        });
      }
      if (url === '/api/libraries/LIB-A/admin/logical-libraries') {
        return jsonResponse(200, {
          version: 1,
          library_serial: 'LIB-A',
          namespace: NS_A,
          items: [
            {
              version: 1,
              id: LL_A1,
              name: 'A1',
              revision: 1,
              resources: { drives: ['DRV-INV'], storage_slots: [1001], ie_slots: [] },
            },
          ],
        });
      }
      if (url === '/api/libraries/LIB-B/admin/logical-libraries') {
        return jsonResponse(200, {
          version: 1,
          library_serial: 'LIB-B',
          namespace: NS_B,
          items: [],
        });
      }
      if (url === '/api/libraries/LIB-A/admin/drives') {
        return jsonResponse(200, {
          version: 1,
          library_serial: 'LIB-A',
          namespace: NS_A,
          inventory_observation: { observed_at: '2026-12-15T05:00:00Z', owner: 1, round: 3 },
          items: [
            // 1. Inventory-only drive: address + barcode, no service_state
            {
              serial: 'DRV-INV',
              address: 256,
              barcode: 'AA001L8',
              owner: 1,
              owner_epoch: 5,
            },
            // 2. Runtime-only drive: state = ready, no mount_state/address/barcode
            {
              serial: 'DRV-RT',
              state: 'ready',
              owner: 2,
              owner_epoch: 5,
            },
            // 3. Handoff-phase drive
            {
              serial: 'DRV-HO',
              address: 258,
              mount_state: 'empty',
              handoff_phase: 'releasing',
              service_state: 'unavailable',
            },
          ],
        });
      }
      if (url === '/api/libraries/LIB-B/admin/drives') {
        return jsonResponse(200, {
          version: 1,
          library_serial: 'LIB-B',
          namespace: NS_B,
          items: [
            {
              serial: 'DRV-B1',
              address: 100,
              mount_state: 'empty',
              service_state: 'idle',
            },
          ],
        });
      }
      if (url === '/api/libraries/LIB-A/admin/drives/DRV-INV') {
        return jsonResponse(200, {
          version: 1,
          library_serial: 'LIB-A',
          namespace: NS_A,
          item: {
            serial: 'DRV-INV',
            address: 256,
            barcode: 'AA001L8',
            owner: 1,
            owner_epoch: 5,
            recall: {
              operation: 'op-recall-1',
              state: 'running',
              volume: 'AA001L8',
            },
          },
        });
      }
      throw new Error(`Unexpected fetch: ${url}`);
    }) as unknown as typeof fetch;

    const user = userEvent.setup();
    renderPage((p) => navigated.push(p));

    // All 4 drives across LIB-A & LIB-B appear
    expect(await screen.findByText('DRV-INV')).toBeInTheDocument();
    expect(screen.getByText('DRV-RT')).toBeInTheDocument();
    expect(screen.getByText('DRV-HO')).toBeInTheDocument();
    expect(screen.getByText('DRV-B1')).toBeInTheDocument();

    // AC01: Strictly read-only & no topology fields
    expect(screen.queryByRole('button', { name: /编辑策略/ })).not.toBeInTheDocument();
    expect(screen.queryByRole('button', { name: /装带|卸带|清洁|启用|禁用/ })).not.toBeInTheDocument();
    expect(screen.queryByText(/owner_epoch/i)).not.toBeInTheDocument();
    expect(screen.queryByText(/Node 1/)).not.toBeInTheDocument();
    expect(screen.queryByText(/执行权/)).not.toBeInTheDocument();

    // AC06: Separate mount & service states, loaded never says "正在写入", handoff shows prominently
    expect(screen.getByText('已装带')).toBeInTheDocument();
    expect(screen.queryByText(/正在写入/)).not.toBeInTheDocument();
    expect(screen.getByText('交还中')).toBeInTheDocument();
    expect(screen.getByText('就绪')).toBeInTheDocument();

    // Clicking barcode navigates to /tapes with barcode under LIB-A
    await user.click(screen.getByRole('button', { name: 'AA001L8' }));
    expect(navigated).toContain('/tapes?barcode=AA001L8');

    // Clicking handoff link navigates to /libraries
    await user.click(screen.getByRole('button', { name: '查看交还' }));
    expect(navigated).toContain('/libraries');

    // Open read-only detail drawer for DRV-INV
    const invRow = screen.getByText('DRV-INV').closest('tr')!;
    await user.click(within(invRow).getByRole('button', { name: '详情' }));
    const drawer = await screen.findByRole('dialog');
    expect(within(drawer).getByText(/驱动器详情 · DRV-INV/)).toBeInTheDocument();

    await waitFor(() => {
      expect(within(drawer).getByText('op-recall-1')).toBeInTheDocument();
    });
    // Detail drawer has ZERO node/owner/policy edit fields
    expect(within(drawer).queryByText(/owner/i)).not.toBeInTheDocument();
    expect(within(drawer).queryByText(/Node 1/)).not.toBeInTheDocument();
    expect(within(drawer).queryByText(/驱动器策略/)).not.toBeInTheDocument();
  });

  it('discards stale drive response when switching from LIB-A to LIB-B (AC02)', async () => {
    let resolveLibADrives: ((val: ReturnType<typeof jsonResponse>) => void) | null = null;
    let libADrivesCallCount = 0;

    global.fetch = jest.fn((url: string) => {
      if (url === '/api/admin/libraries') {
        return Promise.resolve(
          jsonResponse(200, {
            version: 1,
            items: [
              { library_serial: 'LIB-A', name: '库 A', num_of_drives: 1 },
              { library_serial: 'LIB-B', name: '库 B', num_of_drives: 1 },
            ],
          }),
        );
      }
      if (url === '/api/libraries/LIB-A/admin/context') {
        return Promise.resolve(
          jsonResponse(200, {
            version: 1,
            library_serial: 'LIB-A',
            namespace: NS_A,
            window: { first_retained: 1, accepting: 3 },
          }),
        );
      }
      if (url === '/api/libraries/LIB-B/admin/context') {
        return Promise.resolve(
          jsonResponse(200, {
            version: 1,
            library_serial: 'LIB-B',
            namespace: NS_B,
            window: { first_retained: 1, accepting: 2 },
          }),
        );
      }
      if (url === '/api/libraries/LIB-A/admin/logical-libraries') {
        return Promise.resolve(
          jsonResponse(200, { version: 1, library_serial: 'LIB-A', namespace: NS_A, items: [] }),
        );
      }
      if (url === '/api/libraries/LIB-B/admin/logical-libraries') {
        return Promise.resolve(
          jsonResponse(200, { version: 1, library_serial: 'LIB-B', namespace: NS_B, items: [] }),
        );
      }
      if (url === '/api/libraries/LIB-A/admin/drives') {
        libADrivesCallCount += 1;
        if (libADrivesCallCount >= 2) {
          // Delay LIB-A single-library response
          return new Promise((resolve) => {
            resolveLibADrives = resolve;
          });
        }
        return Promise.resolve(
          jsonResponse(200, {
            version: 1,
            library_serial: 'LIB-A',
            namespace: NS_A,
            items: [{ serial: 'DRV-A-OLD', address: 1, mount_state: 'empty', service_state: 'ready' }],
          }),
        );
      }
      if (url === '/api/libraries/LIB-B/admin/drives') {
        return Promise.resolve(
          jsonResponse(200, {
            version: 1,
            library_serial: 'LIB-B',
            namespace: NS_B,
            items: [{ serial: 'DRV-B-NEW', address: 2, mount_state: 'empty', service_state: 'idle' }],
          }),
        );
      }
      return Promise.reject(new Error(`Unexpected fetch: ${url}`));
    }) as unknown as typeof fetch;

    const user = userEvent.setup();
    renderPage();

    expect(await screen.findByText('DRV-B-NEW')).toBeInTheDocument();

    // Switch to LIB-A (which starts a delayed request), then immediately switch to LIB-B
    await user.click(screen.getByRole('button', { name: 'switch-to-LIB-A' }));
    await waitFor(() => {
      expect(resolveLibADrives).not.toBeNull();
    });
    await user.click(screen.getByRole('button', { name: 'switch-to-LIB-B' }));

    // Resolve the stale LIB-A request AFTER switching to LIB-B
    resolveLibADrives!(
      jsonResponse(200, {
        version: 1,
        library_serial: 'LIB-A',
        namespace: NS_A,
        items: [{ serial: 'DRV-A-STALE', address: 1, mount_state: 'empty', service_state: 'ready' }],
      }),
    );

    await waitFor(() => {
      expect(screen.getByText('DRV-B-NEW')).toBeInTheDocument();
    });
    expect(screen.queryByText('DRV-A-STALE')).not.toBeInTheDocument();
  });
});
