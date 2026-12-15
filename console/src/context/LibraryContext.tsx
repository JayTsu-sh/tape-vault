import React, { createContext, useCallback, useContext, useEffect, useMemo, useRef, useState } from 'react';
import {
  fetchAdminLibraries,
  fetchClusterStatus,
  fetchLibraryContext,
  fetchReadyz,
} from '@/services/api';
import {
  ApiError,
  isNamespaceChangedError,
  isQueueFullError,
  isReadOnlyError,
  subscribeApiError,
} from '@/services/http';
import type { ClusterStatus, LibraryContextResponse, LibrarySummary } from '@/services/types';

export type GlobalBannerType = 'degraded' | 'read_only' | 'namespace_changed' | 'queue_full';

export interface GlobalBanner {
  type: GlobalBannerType;
  severity: 'warning' | 'error';
  message: string;
  detail: string;
}

export interface LibraryContextValue {
  cluster: ClusterStatus | null;
  libraries: LibrarySummary[];
  selectedLibrary: string | null;
  activeLibrary: LibrarySummary | null;
  libraryContext: LibraryContextResponse | null;
  namespace: string | null;
  epoch: number | null;
  firstRetainedEpoch: number | null;
  ready: boolean;
  readyMode: string | null;
  isReadOnly: boolean;
  banner: GlobalBanner | null;
  loading: boolean;
  contextLoading: boolean;
  error: string | null;
  selectLibrary: (serial: string) => void;
  refreshAll: () => Promise<void>;
  refreshContext: (serial?: string) => Promise<void>;
  dismissBanner: () => void;
}

const LibraryContext = createContext<LibraryContextValue | null>(null);

function formatErrorDetail(err: ApiError): string {
  if (err.detail && err.detail !== err.error) {
    return `${err.error}：${err.detail}`;
  }
  return err.error || err.rawBody || `HTTP ${err.status}`;
}

export const LibraryProvider: React.FC<{ children: React.ReactNode }> = ({ children }) => {
  const [cluster, setCluster] = useState<ClusterStatus | null>(null);
  const [libraries, setLibraries] = useState<LibrarySummary[]>([]);
  const [selectedLibrary, setSelectedLibrary] = useState<string | null>(null);
  const [libraryContext, setLibraryContext] = useState<LibraryContextResponse | null>(null);
  const [ready, setReady] = useState<boolean>(true);
  const [readyMode, setReadyMode] = useState<string | null>(null);
  const [readyBanner, setReadyBanner] = useState<GlobalBanner | null>(null);
  const [transientBanner, setTransientBanner] = useState<GlobalBanner | null>(null);
  const [loading, setLoading] = useState<boolean>(true);
  const [contextLoading, setContextLoading] = useState<boolean>(false);
  const [error, setError] = useState<string | null>(null);

  const selectedLibraryRef = useRef<string | null>(null);
  selectedLibraryRef.current = selectedLibrary;

  const loadContextForLibrary = useCallback(async (serial: string) => {
    setContextLoading(true);
    try {
      const ctx = await fetchLibraryContext(serial);
      if (selectedLibraryRef.current === serial) {
        setLibraryContext(ctx);
      }
    } catch (err) {
      if (selectedLibraryRef.current === serial) {
        setLibraryContext(null);
        const msg = err instanceof ApiError ? formatErrorDetail(err) : String(err);
        setError(msg);
      }
    } finally {
      if (selectedLibraryRef.current === serial) {
        setContextLoading(false);
      }
    }
  }, []);

  const refreshContext = useCallback(
    async (serial?: string) => {
      const target = serial ?? selectedLibraryRef.current;
      if (!target) {
        return;
      }
      await loadContextForLibrary(target);
    },
    [loadContextForLibrary],
  );

  const refreshAll = useCallback(async () => {
    setLoading(true);
    setError(null);

    const [clusterResult, readyzResult, librariesResult] = await Promise.allSettled([
      fetchClusterStatus(),
      fetchReadyz(),
      fetchAdminLibraries(),
    ]);

    let loadedCluster: ClusterStatus | null = null;
    if (clusterResult.status === 'fulfilled') {
      loadedCluster = clusterResult.value;
      setCluster(loadedCluster);
    } else {
      const err = clusterResult.reason;
      setError(err instanceof ApiError ? formatErrorDetail(err) : String(err));
    }

    if (readyzResult.status === 'fulfilled') {
      const r = readyzResult.value;
      const isReady = r.ready !== false && r.business_ready !== false;
      setReady(isReady);
      setReadyMode(r.mode ?? null);

      if (!isReady) {
        setReadyBanner({
          type: 'degraded',
          severity: 'error',
          message: '集群服务未就绪或处于降级状态',
          detail: r.error || (r.mode ? `当前模式：${r.mode}` : 'readyz 返回未就绪'),
        });
      } else if (r.mode && r.mode.includes('readonly')) {
        setReadyBanner({
          type: 'read_only',
          severity: 'warning',
          message: '当前节点处于只读模式，写操作将被拒绝',
          detail: `当前模式：${r.mode}`,
        });
      } else {
        setReadyBanner(null);
      }
    } else {
      const err = readyzResult.reason;
      setReady(false);
      setReadyMode(null);
      const detail = err instanceof ApiError ? formatErrorDetail(err) : String(err);
      setReadyBanner({
        type: 'degraded',
        severity: 'error',
        message: '集群就绪检查异常（/readyz 不可用）',
        detail,
      });
    }

    let loadedLibraries: LibrarySummary[] = [];
    if (librariesResult.status === 'fulfilled') {
      loadedLibraries = librariesResult.value.items ?? [];
      setLibraries(loadedLibraries);
    }

    const current = selectedLibraryRef.current;
    const hasCurrent = current && loadedLibraries.some((lib) => lib.library_serial === current);
    let nextSelected: string | null = hasCurrent ? current : null;

    if (!nextSelected) {
      const defaultLib = loadedCluster?.default_library ?? null;
      if (defaultLib && loadedLibraries.some((lib) => lib.library_serial === defaultLib)) {
        nextSelected = defaultLib;
      } else if (loadedLibraries.length > 0) {
        nextSelected = loadedLibraries[0].library_serial;
      } else if (defaultLib) {
        nextSelected = defaultLib;
      }
    }

    setSelectedLibrary(nextSelected);
    selectedLibraryRef.current = nextSelected;
    setLoading(false);

    if (nextSelected) {
      await loadContextForLibrary(nextSelected);
    } else {
      setLibraryContext(null);
    }
  }, [loadContextForLibrary]);

  useEffect(() => {
    void refreshAll();
  }, [refreshAll]);

  const selectLibrary = useCallback(
    (serial: string) => {
      if (!serial) {
        return;
      }
      setSelectedLibrary(serial);
      selectedLibraryRef.current = serial;
      setTransientBanner(null);
      void loadContextForLibrary(serial);
    },
    [loadContextForLibrary],
  );

  useEffect(() => {
    return subscribeApiError((err) => {
      if (isNamespaceChangedError(err)) {
        setTransientBanner({
          type: 'namespace_changed',
          severity: 'warning',
          message: '目录命名空间已变化，已自动刷新当前带库上下文',
          detail: formatErrorDetail(err),
        });
        if (selectedLibraryRef.current) {
          void loadContextForLibrary(selectedLibraryRef.current);
        }
      } else if (isReadOnlyError(err)) {
        setTransientBanner({
          type: 'read_only',
          severity: 'warning',
          message: '当前节点为只读模式，无法执行写操作',
          detail: formatErrorDetail(err),
        });
      } else if (isQueueFullError(err)) {
        setTransientBanner({
          type: 'queue_full',
          severity: 'warning',
          message: '管理任务队列已满，请稍后重试',
          detail: formatErrorDetail(err),
        });
      }
    });
  }, [loadContextForLibrary]);

  const dismissBanner = useCallback(() => {
    setTransientBanner(null);
  }, []);

  const activeLibrary = useMemo(() => {
    if (!selectedLibrary) {
      return null;
    }
    return libraries.find((lib) => lib.library_serial === selectedLibrary) ?? null;
  }, [libraries, selectedLibrary]);

  const isReadOnly = useMemo(() => {
    return (
      Boolean(readyMode && readyMode.includes('readonly')) ||
      transientBanner?.type === 'read_only'
    );
  }, [readyMode, transientBanner]);

  const banner = transientBanner ?? readyBanner;

  const value = useMemo<LibraryContextValue>(
    () => ({
      cluster,
      libraries,
      selectedLibrary,
      activeLibrary,
      libraryContext,
      namespace: libraryContext?.namespace ?? null,
      epoch: libraryContext?.window?.accepting ?? null,
      firstRetainedEpoch: libraryContext?.window?.first_retained ?? null,
      ready,
      readyMode,
      isReadOnly,
      banner,
      loading,
      contextLoading,
      error,
      selectLibrary,
      refreshAll,
      refreshContext,
      dismissBanner,
    }),
    [
      cluster,
      libraries,
      selectedLibrary,
      activeLibrary,
      libraryContext,
      ready,
      readyMode,
      isReadOnly,
      banner,
      loading,
      contextLoading,
      error,
      selectLibrary,
      refreshAll,
      refreshContext,
      dismissBanner,
    ],
  );

  return <LibraryContext.Provider value={value}>{children}</LibraryContext.Provider>;
};

export function useLibraryContext(): LibraryContextValue {
  const ctx = useContext(LibraryContext);
  if (!ctx) {
    throw new Error('useLibraryContext must be used within a LibraryProvider');
  }
  return ctx;
}
