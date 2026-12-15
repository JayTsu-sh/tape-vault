import { apiRequest } from './http';
import type { ApiResponse } from './http';
import { buildManagementRequest } from './tasksApi';
import type { ManagementRequestEnvelope, ManagementTask } from './tasksApi';
import type { LibrarySummary } from './types';

export type LibraryHandoffPhase =
  | 'releasing'
  | 'released'
  | 'loading'
  | 'blocked'
  | 'online'
  | 'failed';

export interface LibraryHandoff {
  library_serial: string;
  namespace: string;
  operation: string;
  release: string | null;
  phase: LibraryHandoffPhase;
  release_key?: number | null;
  release_retry_used?: boolean;
  attempt_key?: number | null;
  owner_epoch?: number | null;
  devices?: string[];
  detail?: string | null;
}

export type LibraryHandoffRequest =
  | { action: 'release' }
  | { action: 'acquire'; release: string };

export interface LibraryInventoryDetail {
  owner?: number | null;
  round?: number | null;
  observed_at?: string | null;
  drives?: Array<Record<string, unknown>>;
  volumes?: Array<Record<string, unknown>>;
  slot_layout?: Record<string, unknown> | null;
  [key: string]: unknown;
}

export interface LibraryDetailView extends Omit<LibrarySummary, 'inventory'> {
  inventory?: LibraryInventoryDetail | null;
  handoff?: LibraryHandoff | null;
  [key: string]: unknown;
}

export interface LibraryDetailResponse {
  version: number;
  library_serial: string;
  namespace: string;
  library: LibraryDetailView;
}

export interface LibraryRescanChange extends Record<string, unknown> {
  kind: 'library-rescan';
}

export function isHandoffInProgress(phase: LibraryHandoffPhase): boolean {
  return phase === 'releasing' || phase === 'loading';
}

export function rescanLibraryPath(serial: string): string {
  return `/libraries/${encodeURIComponent(serial)}/admin/library/rescan`;
}

export function handoffPath(serial: string, operation: string): string {
  return `/libraries/${encodeURIComponent(serial)}/admin/library/handoffs/${encodeURIComponent(operation)}`;
}

export function buildRescanRequest(
  serial: string,
  namespace: string,
  epoch: number,
  operation?: string,
): ManagementRequestEnvelope<LibraryRescanChange> {
  return buildManagementRequest<LibraryRescanChange>({
    library: serial,
    namespace,
    epoch,
    operation,
    change: { kind: 'library-rescan' },
  });
}

export async function getLibraryDetail(
  serial: string,
  namespace: string,
  signal?: AbortSignal,
): Promise<LibraryDetailResponse> {
  const res = await apiRequest<LibraryDetailResponse>(
    `/libraries/${encodeURIComponent(serial)}/admin/library`,
    {
      method: 'GET',
      namespace,
      signal,
    },
  );
  return res.data;
}

export async function rescanLibrary(
  serial: string,
  namespace: string,
  epoch: number,
  operation?: string,
): Promise<ApiResponse<ManagementTask>> {
  const request = buildRescanRequest(serial, namespace, epoch, operation);
  return apiRequest<ManagementTask>(rescanLibraryPath(serial), {
    method: 'POST',
    namespace,
    body: request,
  });
}

export async function submitLibraryHandoff(
  serial: string,
  namespace: string,
  operation: string,
  payload: LibraryHandoffRequest,
): Promise<ApiResponse<LibraryHandoff>> {
  return apiRequest<LibraryHandoff>(handoffPath(serial, operation), {
    method: 'PUT',
    namespace,
    body: payload,
  });
}

export async function getLibraryHandoff(
  serial: string,
  namespace: string,
  operation: string,
  options?: { signal?: AbortSignal; silent?: boolean },
): Promise<LibraryHandoff> {
  const res = await apiRequest<LibraryHandoff>(handoffPath(serial, operation), {
    method: 'GET',
    namespace,
    signal: options?.signal,
    silent: options?.silent,
  });
  return res.data;
}
