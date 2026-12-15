import { apiRequest } from './http';
import type { SubmitStatefulActionParams } from './pendingIntents';

export interface LogicalLibraryResources {
  drives: string[];
  storage_slots: number[];
  ie_slots: number[];
}

export interface LogicalLibraryRecord {
  version: number;
  id: string;
  name: string;
  revision: number;
  resources: LogicalLibraryResources;
  reconciliation?: Record<string, unknown> | null;
}

export interface LogicalLibraryListResponse {
  version: number;
  library_serial: string;
  namespace: string;
  items: LogicalLibraryRecord[];
  inventory?: Record<string, unknown> | null;
  unallocated_resources?: LogicalLibraryResources | null;
}

export interface LogicalLibraryDetailResponse {
  version: number;
  library_serial: string;
  namespace: string;
  logical_library: LogicalLibraryRecord;
  inventory?: Record<string, unknown> | null;
  reconciliation?: Record<string, unknown> | null;
}

export interface CreateLogicalLibraryPayload {
  version?: 1;
  id: string;
  name: string;
  resources: LogicalLibraryResources;
}

export interface CreateLogicalLibraryResponse {
  version: number;
  library_serial: string;
  namespace: string;
  logical_library: LogicalLibraryRecord;
}

export interface LogicalLibraryReplacement {
  name: string;
  resources: LogicalLibraryResources;
}

export interface ReplaceLogicalLibraryPayload {
  version?: 1;
  revision: number;
  operation: string;
  replacement: LogicalLibraryReplacement;
}

export interface DeleteLogicalLibraryPayload {
  version?: 1;
  revision: number;
  operation: string;
  replacement?: null;
}

export interface LogicalLibraryChangeReceipt {
  version: number;
  library_serial: string;
  namespace: string;
  operation: string;
  deleted: boolean;
  logical_library: LogicalLibraryRecord;
  fingerprint: string;
}

export interface LogicalLibraryActivationReceipt {
  version?: number;
  library_serial: string;
  namespace: string;
  operation: string;
  release?: string | null;
  status: string;
  logical_library?: LogicalLibraryRecord | null;
  plan_sha256?: string | null;
  [key: string]: unknown;
}

export function logicalLibrariesBasePath(serial: string): string {
  return `/libraries/${encodeURIComponent(serial)}/admin/logical-libraries`;
}

export function logicalLibraryItemPath(serial: string, selector: string): string {
  return `${logicalLibrariesBasePath(serial)}/${encodeURIComponent(selector)}`;
}

export function logicalLibraryChangePath(serial: string, id: string, operation: string): string {
  return `${logicalLibraryItemPath(serial, id)}/changes/${encodeURIComponent(operation)}`;
}

export function logicalLibraryActivationPath(serial: string, operation: string): string {
  return `${logicalLibrariesBasePath(serial)}/activation/${encodeURIComponent(operation)}`;
}

export async function listLogicalLibraries(
  serial: string,
  namespace: string,
  signal?: AbortSignal,
): Promise<LogicalLibraryListResponse> {
  const res = await apiRequest<LogicalLibraryListResponse>(logicalLibrariesBasePath(serial), {
    method: 'GET',
    namespace,
    signal,
  });
  return res.data;
}

export async function getLogicalLibrary(
  serial: string,
  namespace: string,
  selector: string,
  signal?: AbortSignal,
): Promise<LogicalLibraryDetailResponse> {
  const res = await apiRequest<LogicalLibraryDetailResponse>(
    logicalLibraryItemPath(serial, selector),
    {
      method: 'GET',
      namespace,
      signal,
    },
  );
  return res.data;
}

export function buildCreateLogicalLibraryBody(payload: CreateLogicalLibraryPayload) {
  return {
    version: 1 as const,
    id: payload.id,
    name: payload.name,
    resources: {
      drives: [...payload.resources.drives],
      storage_slots: [...payload.resources.storage_slots],
      ie_slots: [...payload.resources.ie_slots],
    },
  };
}

export async function createLogicalLibrary(
  serial: string,
  namespace: string,
  payload: CreateLogicalLibraryPayload,
): Promise<CreateLogicalLibraryResponse> {
  const res = await apiRequest<CreateLogicalLibraryResponse>(logicalLibrariesBasePath(serial), {
    method: 'POST',
    namespace,
    body: buildCreateLogicalLibraryBody(payload),
  });
  return res.data;
}

export function buildReplaceLogicalLibraryBody(payload: ReplaceLogicalLibraryPayload) {
  return {
    version: 1 as const,
    revision: payload.revision,
    operation: payload.operation,
    replacement: {
      name: payload.replacement.name,
      resources: {
        drives: [...payload.replacement.resources.drives],
        storage_slots: [...payload.replacement.resources.storage_slots],
        ie_slots: [...payload.replacement.resources.ie_slots],
      },
    },
  };
}

export async function replaceLogicalLibrary(
  serial: string,
  namespace: string,
  id: string,
  payload: ReplaceLogicalLibraryPayload,
): Promise<LogicalLibraryChangeReceipt> {
  const res = await apiRequest<LogicalLibraryChangeReceipt>(logicalLibraryItemPath(serial, id), {
    method: 'PATCH',
    namespace,
    body: buildReplaceLogicalLibraryBody(payload),
  });
  return res.data;
}

export function buildDeleteLogicalLibraryBody(payload: DeleteLogicalLibraryPayload) {
  return {
    version: 1 as const,
    revision: payload.revision,
    operation: payload.operation,
    replacement: null,
  };
}

export async function deleteLogicalLibrary(
  serial: string,
  namespace: string,
  id: string,
  payload: DeleteLogicalLibraryPayload,
): Promise<LogicalLibraryChangeReceipt> {
  const res = await apiRequest<LogicalLibraryChangeReceipt>(logicalLibraryItemPath(serial, id), {
    method: 'DELETE',
    namespace,
    body: buildDeleteLogicalLibraryBody(payload),
  });
  return res.data;
}

export async function getLogicalLibraryChangeStatus(
  serial: string,
  namespace: string,
  id: string,
  operation: string,
  signal?: AbortSignal,
): Promise<LogicalLibraryChangeReceipt> {
  const res = await apiRequest<LogicalLibraryChangeReceipt>(
    logicalLibraryChangePath(serial, id, operation),
    {
      method: 'GET',
      namespace,
      signal,
    },
  );
  return res.data;
}

export async function getLogicalLibraryActivationStatus(
  serial: string,
  namespace: string,
  operation: string,
  signal?: AbortSignal,
): Promise<LogicalLibraryActivationReceipt> {
  const res = await apiRequest<LogicalLibraryActivationReceipt>(
    logicalLibraryActivationPath(serial, operation),
    {
      method: 'GET',
      namespace,
      signal,
    },
  );
  return res.data;
}

export function buildCreateLogicalLibraryAction(
  serial: string,
  namespace: string,
  payload: CreateLogicalLibraryPayload,
): SubmitStatefulActionParams {
  return {
    operation: payload.id,
    librarySerial: serial,
    namespace,
    kind: 'logical-library-create',
    summary: `创建逻辑带库 ${payload.name}`,
    method: 'POST',
    path: logicalLibrariesBasePath(serial),
    body: buildCreateLogicalLibraryBody(payload),
    statusPath: logicalLibraryItemPath(serial, payload.id),
  };
}

export function buildReplaceLogicalLibraryAction(
  serial: string,
  namespace: string,
  id: string,
  payload: ReplaceLogicalLibraryPayload,
): SubmitStatefulActionParams {
  return {
    operation: payload.operation,
    librarySerial: serial,
    namespace,
    kind: 'logical-library-replace',
    summary: `更新逻辑带库 ${payload.replacement.name}（rev ${payload.revision}）`,
    method: 'PATCH',
    path: logicalLibraryItemPath(serial, id),
    body: buildReplaceLogicalLibraryBody(payload),
    statusPath: logicalLibraryChangePath(serial, id, payload.operation),
  };
}

export function buildDeleteLogicalLibraryAction(
  serial: string,
  namespace: string,
  id: string,
  name: string,
  payload: DeleteLogicalLibraryPayload,
): SubmitStatefulActionParams {
  return {
    operation: payload.operation,
    librarySerial: serial,
    namespace,
    kind: 'logical-library-delete',
    summary: `删除逻辑带库 ${name}（rev ${payload.revision}）`,
    method: 'DELETE',
    path: logicalLibraryItemPath(serial, id),
    body: buildDeleteLogicalLibraryBody(payload),
    statusPath: logicalLibraryChangePath(serial, id, payload.operation),
  };
}
