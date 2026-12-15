import { apiRequest } from './http';
import type {
  AdminLibrariesResponse,
  ClusterStatus,
  LibraryContextResponse,
  ReadyzResponse,
} from './types';

export async function fetchClusterStatus(signal?: AbortSignal): Promise<ClusterStatus> {
  const res = await apiRequest<ClusterStatus>('/cluster', { signal });
  return res.data;
}

export async function fetchReadyz(
  librarySerial?: string,
  signal?: AbortSignal,
): Promise<ReadyzResponse> {
  const query = librarySerial ? `?library=${encodeURIComponent(librarySerial)}` : '';
  const res = await apiRequest<ReadyzResponse>(`/readyz${query}`, { signal, silent: true });
  return res.data;
}

export async function fetchAdminLibraries(
  librarySerial?: string,
  signal?: AbortSignal,
): Promise<AdminLibrariesResponse> {
  const query = librarySerial ? `?library=${encodeURIComponent(librarySerial)}` : '';
  const res = await apiRequest<AdminLibrariesResponse>(`/admin/libraries${query}`, { signal });
  return res.data;
}

export async function fetchLibraryContext(
  librarySerial: string,
  signal?: AbortSignal,
): Promise<LibraryContextResponse> {
  const res = await apiRequest<LibraryContextResponse>(
    `/libraries/${encodeURIComponent(librarySerial)}/admin/context`,
    { signal },
  );
  return res.data;
}
