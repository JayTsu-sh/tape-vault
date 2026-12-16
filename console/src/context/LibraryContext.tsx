import React, {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
} from 'react';
import { fetchAdminLibraries, fetchLibraryContext } from '@/services/api';
import {
  formatUserFacingError,
  isContextStaleError,
  isQueueFullError,
  isReadOnlyConsole,
  isReadOnlyError,
  subscribeApiError,
} from '@/services/http';
import type {
  ConsoleScopeFilter,
  LibraryContextResponse,
  LibrarySummary,
} from '@/services/types';

export const ALL_LIBRARIES = '__ALL__';

export type GlobalBannerType =
  | 'degraded'
  | 'read_only'
  | 'namespace_changed'
  | 'queue_full'
  | 'partial_failure';

export interface GlobalBanner {
  type: GlobalBannerType;
  severity: 'warning' | 'error';
  message: string;
  detail: string;
}

export interface SharedIeReturnContext {
  label?: string;
  source?: string;
  taskId?: string;
  onReturn?: () => void;
}

export interface SharedIeDrawerState {
  open: boolean;
  librarySerial: string | null;
  returnContext: SharedIeReturnContext | null;
}

export interface LibraryContextValue {
  libraries: LibrarySummary[];
  pendingLibraries?: LibrarySummary[];
  /** Selected library serial, or ALL_LIBRARIES ('__ALL__') when viewing all physical libraries. */
  selectedLibrary: string | null;
  /** True when the global scope is set to ALL_LIBRARIES. */
  isAllLibraries: boolean;
  /** Concrete library serial when a single library is selected; null when ALL_LIBRARIES. */
  selectedLibrarySerial: string | null;
  activeLibrary: LibrarySummary | null;
  libraryContext: LibraryContextResponse | null;
  contextsByLibrary: Record<string, LibraryContextResponse>;
  libraryLoadErrors: Record<string, string>;
  partialFailureMessage: string | null;
  pageRefreshedAt: string | null;
  scopeFilter: ConsoleScopeFilter;
  sharedIeDrawer: SharedIeDrawerState;
  namespace: string | null;
  epoch: number | null;
  firstRetainedEpoch: number | null;
  ready: boolean | null;
  readyMode: string | null;
  isReadOnly: boolean;
  banner: GlobalBanner | null;
  loading: boolean;
  contextLoading: boolean;
  error: string | null;
  selectLibrary: (serial: string) => void;
  setScopeFilter: (next: Partial<ConsoleScopeFilter>) => void;
  navigateWithScope: (path: string, scope?: Partial<ConsoleScopeFilter>) => void;
  getContextForLibrary: (serial: string) => Promise<LibraryContextResponse | null>;
  setLibraryLoadError: (serial: string, err: unknown) => void;
  clearLibraryLoadError: (serial: string) => void;
  clearAllLibraryLoadErrors: () => void;
  openSharedIeDrawer: (librarySerial: string, returnContext?: SharedIeReturnContext) => void;
  closeSharedIeDrawer: () => void;
  refreshAll: () => Promise<void>;
  refreshContext: (serial?: string) => Promise<void>;
  dismissBanner: () => void;
}

export interface LibraryProviderProps {
  children: React.ReactNode;
  onNavigate?: (path: string) => void;
}

const LibraryContext = createContext<LibraryContextValue | null>(null);

function isAbortError(err: unknown): boolean {
  if (err instanceof Error && err.name === 'AbortError') {
    return true;
  }
  return (
    typeof err === 'object' &&
    err !== null &&
    (err as { name?: unknown }).name === 'AbortError'
  );
}

export const LibraryProvider: React.FC<LibraryProviderProps> = ({ children, onNavigate }) => {
  const [pendingLibraries, setPendingLibraries] = useState<LibrarySummary[]>([]);
  const [libraries, setLibraries] = useState<LibrarySummary[]>([]);
  const [selectedLibrary, setSelectedLibrary] = useState<string | null>(ALL_LIBRARIES);
  const [libraryContext, setLibraryContext] = useState<LibraryContextResponse | null>(null);
  const [contextsByLibrary, setContextsByLibrary] = useState<
    Record<string, LibraryContextResponse>
  >({});
  const [libraryLoadErrors, setLibraryLoadErrors] = useState<Record<string, string>>({});
  const [pageRefreshedAt, setPageRefreshedAt] = useState<string | null>(null);
  const [scopeFilter, setScopeFilterState] = useState<ConsoleScopeFilter>({
    librarySerial: ALL_LIBRARIES,
  });
  const [sharedIeDrawer, setSharedIeDrawer] = useState<SharedIeDrawerState>({
    open: false,
    librarySerial: null,
    returnContext: null,
  });
  const [ready, setReady] = useState<boolean | null>(null);
  const [transientBanner, setTransientBanner] = useState<GlobalBanner | null>(null);
  const [loading, setLoading] = useState<boolean>(true);
  const [contextLoading, setContextLoading] = useState<boolean>(false);
  const [error, setError] = useState<string | null>(null);

  const selectedLibraryRef = useRef<string | null>(ALL_LIBRARIES);
  selectedLibraryRef.current = selectedLibrary;

  // Monotonic sequence counters & AbortControllers to discard stale responses (AC02)
  const selectionSeqRef = useRef<number>(0);
  const refreshAllSeqRef = useRef<number>(0);
  const activeContextAbortRef = useRef<AbortController | null>(null);
  const perLibraryAbortRef = useRef<Map<string, AbortController>>(new Map());
  const perLibrarySeqRef = useRef<Map<string, number>>(new Map());
  const contextsByLibraryRef = useRef<Record<string, LibraryContextResponse>>({});
  contextsByLibraryRef.current = contextsByLibrary;

  const setLibraryLoadError = useCallback((serial: string, err: unknown) => {
    const message = typeof err === 'string' ? err : formatUserFacingError(err);
    setLibraryLoadErrors((prev) => {
      if (prev[serial] === message) {
        return prev;
      }
      return { ...prev, [serial]: message };
    });
  }, []);

  const clearLibraryLoadError = useCallback((serial: string) => {
    setLibraryLoadErrors((prev) => {
      if (!(serial in prev)) {
        return prev;
      }
      const next = { ...prev };
      delete next[serial];
      return next;
    });
  }, []);

  const clearAllLibraryLoadErrors = useCallback(() => {
    setLibraryLoadErrors({});
  }, []);

  const getContextForLibrary = useCallback(
    async (serial: string): Promise<LibraryContextResponse | null> => {
      if (!serial || serial === ALL_LIBRARIES) {
        return null;
      }

      const prevController = perLibraryAbortRef.current.get(serial);
      if (prevController) {
        prevController.abort();
      }

      const controller = new AbortController();
      perLibraryAbortRef.current.set(serial, controller);
      const reqSeq = (perLibrarySeqRef.current.get(serial) ?? 0) + 1;
      perLibrarySeqRef.current.set(serial, reqSeq);

      try {
        const ctx = await fetchLibraryContext(serial, controller.signal);
        if (perLibrarySeqRef.current.get(serial) !== reqSeq) {
          return null;
        }
        setContextsByLibrary((prev) => ({ ...prev, [serial]: ctx }));
        clearLibraryLoadError(serial);
        return ctx;
      } catch (err) {
        if (isAbortError(err) || perLibrarySeqRef.current.get(serial) !== reqSeq) {
          return null;
        }
        setLibraryLoadError(serial, err);
        throw err;
      } finally {
        if (perLibraryAbortRef.current.get(serial) === controller) {
          perLibraryAbortRef.current.delete(serial);
        }
      }
    },
    [clearLibraryLoadError, setLibraryLoadError],
  );

  const loadContextForActiveLibrary = useCallback(
    async (serial: string, expectedSelectionSeq: number) => {
      if (!serial || serial === ALL_LIBRARIES) {
        setLibraryContext(null);
        setContextLoading(false);
        return;
      }

      if (activeContextAbortRef.current) {
        activeContextAbortRef.current.abort();
      }
      const controller = new AbortController();
      activeContextAbortRef.current = controller;

      setContextLoading(true);
      try {
        const ctx = await fetchLibraryContext(serial, controller.signal);
        if (
          selectionSeqRef.current !== expectedSelectionSeq ||
          selectedLibraryRef.current !== serial
        ) {
          // Discard stale response after user switched libraries (AC02)
          return;
        }
        setContextsByLibrary((prev) => ({ ...prev, [serial]: ctx }));
        setLibraryContext(ctx);
        clearLibraryLoadError(serial);
      } catch (err) {
        if (
          isAbortError(err) ||
          selectionSeqRef.current !== expectedSelectionSeq ||
          selectedLibraryRef.current !== serial
        ) {
          return;
        }
        setLibraryContext(null);
        setError(formatUserFacingError(err));
        setLibraryLoadError(serial, err);
      } finally {
        if (
          selectionSeqRef.current === expectedSelectionSeq &&
          selectedLibraryRef.current === serial
        ) {
          setContextLoading(false);
        }
        if (activeContextAbortRef.current === controller) {
          activeContextAbortRef.current = null;
        }
      }
    },
    [clearLibraryLoadError, setLibraryLoadError],
  );

  const refreshContext = useCallback(
    async (serial?: string) => {
      const target = serial ?? selectedLibraryRef.current;
      if (!target || target === ALL_LIBRARIES) {
        return;
      }
      const seq = selectionSeqRef.current;
      await loadContextForActiveLibrary(target, seq);
    },
    [loadContextForActiveLibrary],
  );

  /**
   * Re-queries saved library metadata only. NEVER triggers a device rescan (AC03).
   */
  const refreshAll = useCallback(async () => {
    const reqSeq = refreshAllSeqRef.current + 1;
    refreshAllSeqRef.current = reqSeq;

    setLoading(true);
    setError(null);

    let loadedLibraries: LibrarySummary[] | undefined;
    try {
      const res = await fetchAdminLibraries();
      if (refreshAllSeqRef.current !== reqSeq) {
        return;
      }
      setPendingLibraries((res.items ?? []).filter(row => row.registration_pending));
      loadedLibraries = (res.items ?? []).filter(row => !row.registration_pending);
      setLibraries(loadedLibraries);
      setReady(true);
    } catch (err) {
      if (refreshAllSeqRef.current !== reqSeq) {
        return;
      }
      setReady(false);
      setError(formatUserFacingError(err));
    }

    if (refreshAllSeqRef.current !== reqSeq) {
      return;
    }

    setPageRefreshedAt(new Date().toISOString());

    const current = selectedLibraryRef.current;
    // Keep ALL_LIBRARIES as initial/default scope; only clear if a concrete library disappeared
    if (
      current &&
      current !== ALL_LIBRARIES &&
      loadedLibraries &&
      !loadedLibraries.some((lib) => lib.library_serial === current)
    ) {
      selectionSeqRef.current += 1;
      setSelectedLibrary(ALL_LIBRARIES);
      selectedLibraryRef.current = ALL_LIBRARIES;
      setScopeFilterState({ librarySerial: ALL_LIBRARIES });
      setLibraryContext(null);
    }

    setLoading(false);

    const activeSerial = selectedLibraryRef.current;
    if (activeSerial && activeSerial !== ALL_LIBRARIES) {
      await loadContextForActiveLibrary(activeSerial, selectionSeqRef.current);
    } else {
      setLibraryContext(null);
    }
  }, [loadContextForActiveLibrary]);

  useEffect(() => {
    void refreshAll();
    return () => {
      activeContextAbortRef.current?.abort();
      perLibraryAbortRef.current.forEach((ctrl) => ctrl.abort());
      perLibraryAbortRef.current.clear();
    };
  }, [refreshAll]);

  const selectLibrary = useCallback(
    (serial: string) => {
      const next = serial || ALL_LIBRARIES;
      selectionSeqRef.current += 1;
      const nextSeq = selectionSeqRef.current;

      if (activeContextAbortRef.current) {
        activeContextAbortRef.current.abort();
        activeContextAbortRef.current = null;
      }

      setSelectedLibrary(next);
      selectedLibraryRef.current = next;
      setScopeFilterState({ librarySerial: next });
      setTransientBanner(null);

      if (next === ALL_LIBRARIES) {
        setLibraryContext(null);
        setContextLoading(false);
      } else {
        // Clear previous library's context immediately so stale data never bleeds across libraries
        setLibraryContext(contextsByLibraryRef.current[next] ?? null);
        void loadContextForActiveLibrary(next, nextSeq);
      }
    },
    [loadContextForActiveLibrary],
  );

  const setScopeFilter = useCallback(
    (next: Partial<ConsoleScopeFilter>) => {
      if (next.librarySerial !== undefined && next.librarySerial !== selectedLibraryRef.current) {
        const targetLib = next.librarySerial || ALL_LIBRARIES;
        selectionSeqRef.current += 1;
        const nextSeq = selectionSeqRef.current;
        if (activeContextAbortRef.current) {
          activeContextAbortRef.current.abort();
          activeContextAbortRef.current = null;
        }
        setSelectedLibrary(targetLib);
        selectedLibraryRef.current = targetLib;
        setScopeFilterState({
          librarySerial: targetLib,
          logicalLibraryId: targetLib === ALL_LIBRARIES ? undefined : next.logicalLibraryId,
          poolId: targetLib === ALL_LIBRARIES ? undefined : next.poolId,
        });
        if (targetLib === ALL_LIBRARIES) {
          setLibraryContext(null);
          setContextLoading(false);
        } else {
          setLibraryContext(contextsByLibraryRef.current[targetLib] ?? null);
          void loadContextForActiveLibrary(targetLib, nextSeq);
        }
        return;
      }

      setScopeFilterState((prev) => ({
        ...prev,
        ...next,
        librarySerial: next.librarySerial ?? prev.librarySerial,
      }));
    },
    [loadContextForActiveLibrary],
  );

  const navigateWithScope = useCallback(
    (path: string, scope?: Partial<ConsoleScopeFilter>) => {
      if (scope) {
        setScopeFilter(scope);
      }
      onNavigate?.(path);
    },
    [onNavigate, setScopeFilter],
  );

  const openSharedIeDrawer = useCallback(
    (librarySerial: string, returnContext?: SharedIeReturnContext) => {
      if (!librarySerial || librarySerial === ALL_LIBRARIES) {
        return;
      }
      setSharedIeDrawer({
        open: true,
        librarySerial,
        returnContext: returnContext ?? null,
      });
    },
    [],
  );

  const closeSharedIeDrawer = useCallback(() => {
    setSharedIeDrawer((prev) => {
      prev.returnContext?.onReturn?.();
      return {
        open: false,
        librarySerial: prev.librarySerial,
        returnContext: null,
      };
    });
  }, []);

  useEffect(() => {
    return subscribeApiError((err) => {
      if (isContextStaleError(err)) {
        setTransientBanner({
          type: 'namespace_changed',
          severity: 'warning',
          message: '当前资源状态已更新，已自动同步最新视图',
          detail: formatUserFacingError(err),
        });
        const current = selectedLibraryRef.current;
        if (current && current !== ALL_LIBRARIES) {
          void loadContextForActiveLibrary(current, selectionSeqRef.current);
        }
      } else if (isReadOnlyError(err)) {
        setTransientBanner({
          type: 'read_only',
          severity: 'warning',
          message: '当前暂不支持变更操作，请稍后再试',
          detail: formatUserFacingError(err),
        });
      } else if (isQueueFullError(err)) {
        setTransientBanner({
          type: 'queue_full',
          severity: 'warning',
          message: '当前任务队列繁忙，请稍后重试',
          detail: formatUserFacingError(err),
        });
      }
    });
  }, [loadContextForActiveLibrary]);

  const dismissBanner = useCallback(() => {
    setTransientBanner(null);
  }, []);

  const isAllLibraries = !selectedLibrary || selectedLibrary === ALL_LIBRARIES;
  const selectedLibrarySerial = isAllLibraries ? null : selectedLibrary;

  const activeLibrary = useMemo(() => {
    if (!selectedLibrarySerial) {
      return null;
    }
    return libraries.find((lib) => lib.library_serial === selectedLibrarySerial) ?? null;
  }, [libraries, selectedLibrarySerial]);

  const partialFailureMessage = useMemo(() => {
    const total = libraries.length;
    if (total === 0) {
      return null;
    }
    const failedSerials = libraries
      .map((lib) => lib.library_serial)
      .filter((serial) => Boolean(libraryLoadErrors[serial]));
    if (failedSerials.length === 0) {
      return null;
    }
    const loaded = total - failedSerials.length;
    return `已获取 ${loaded}/${total} 座带库，统计仅含已加载的带库`;
  }, [libraries, libraryLoadErrors]);

  const isReadOnly = useMemo(() => {
    return isReadOnlyConsole() || transientBanner?.type === 'read_only';
  }, [transientBanner]);

  const banner = transientBanner;

  const value = useMemo<LibraryContextValue>(
    () => ({
      libraries,
      pendingLibraries,
      selectedLibrary,
      isAllLibraries,
      selectedLibrarySerial,
      activeLibrary,
      libraryContext,
      contextsByLibrary,
      libraryLoadErrors,
      partialFailureMessage,
      pageRefreshedAt,
      scopeFilter,
      sharedIeDrawer,
      namespace: libraryContext?.namespace ?? null,
      epoch: libraryContext?.window?.accepting ?? null,
      firstRetainedEpoch: libraryContext?.window?.first_retained ?? null,
      ready,
      readyMode: null,
      isReadOnly,
      banner,
      loading,
      contextLoading,
      error,
      selectLibrary,
      setScopeFilter,
      navigateWithScope,
      getContextForLibrary,
      setLibraryLoadError,
      clearLibraryLoadError,
      clearAllLibraryLoadErrors,
      openSharedIeDrawer,
      closeSharedIeDrawer,
      refreshAll,
      refreshContext,
      dismissBanner,
    }),
    [
      libraries,
      pendingLibraries,
      selectedLibrary,
      isAllLibraries,
      selectedLibrarySerial,
      activeLibrary,
      libraryContext,
      contextsByLibrary,
      libraryLoadErrors,
      partialFailureMessage,
      pageRefreshedAt,
      scopeFilter,
      sharedIeDrawer,
      ready,
      isReadOnly,
      banner,
      loading,
      contextLoading,
      error,
      selectLibrary,
      setScopeFilter,
      navigateWithScope,
      getContextForLibrary,
      setLibraryLoadError,
      clearLibraryLoadError,
      clearAllLibraryLoadErrors,
      openSharedIeDrawer,
      closeSharedIeDrawer,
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
