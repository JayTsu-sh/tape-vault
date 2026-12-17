import { apiRequest } from './http';
import type { AdminLibrariesResponse, LibrarySummary } from './types';

export async function availableLibraries(signal: AbortSignal) {
  const { data } = await apiRequest<AdminLibrariesResponse>('/admin/libraries?scope=available', {
    signal,
  });
  if (
    !Array.isArray(data.items) ||
    data.items.some((row) => !row.library_serial || !row.membership_revision)
  ) {
    throw new Error('无法确认可添加的设备，请检查服务是否支持带库纳管。');
  }
  return data.items;
}

interface Receipt {
  version: number;
  operation: string;
  library_serial: string;
  managed: boolean;
  registration_pending: boolean;
}

export async function changeMembership(library: LibrarySummary, managed: boolean, operation: string) {
  const { library_serial, namespace, membership_revision, name, device } = library;
  if (!membership_revision || (!namespace && !library.registration_pending)) {
    throw new Error('缺少带库标识或纳管版本，请刷新列表后重试。');
  }
  const path = managed ? '/admin/libraries' : '/admin/libraries/' + encodeURIComponent(library_serial);
  const { data } = await apiRequest<Receipt>(path, {
    method: managed ? 'POST' : 'DELETE',
    namespace: namespace || undefined,
    body: {
      version: 1,
      operation,
      library_serial,
      membership_revision,
      ...(managed ? { name, ...(device ? { device } : {}) } : {}),
    },
  });
  if (
    data?.version !== 1 ||
    data.operation !== operation ||
    data.library_serial !== library_serial ||
    data.managed !== managed
  ) {
    throw new Error('操作回执与请求不一致，请刷新带库列表核对结果。');
  }
  return data;
}
