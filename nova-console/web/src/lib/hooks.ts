import { useCallback, useEffect, useRef, useState, useSyncExternalStore } from "react";

export type Resource<T> = { data: T | undefined; error: unknown; isLoading: boolean; reload: () => void };

/**
 * Loads something, and again after `interval` milliseconds while the page is visible. The last data stays until
 * there is new, also if a later attempt fails, so nothing jumps. A `key` of null loads nothing.
 */
export function useResource<T>(key: string | null, load: (signal: AbortSignal) => Promise<T>, interval = 0): Resource<T> {
  const [state, setState] = useState<{ key: string | null; data?: T; error?: unknown }>({ key: null });
  const [isLoading, setLoading] = useState(false);
  const [round, setRound] = useState(0);
  const latest = useRef(load);
  latest.current = load;

  useEffect(() => {
    if (key === null) return;
    const controller = new AbortController();
    let timer = 0;
    const run = async () => {
      if (document.hidden && interval) return void (timer = window.setTimeout(run, interval));
      setLoading(true);
      try {
        const data = await latest.current(controller.signal);
        if (!controller.signal.aborted) setState({ key, data });
      } catch (error) {
        if (!controller.signal.aborted) setState((old) => ({ key, data: old.key === key ? old.data : undefined, error }));
      }
      if (controller.signal.aborted) return;
      setLoading(false);
      if (interval) timer = window.setTimeout(run, interval);
    };
    run();
    return () => (controller.abort(), clearTimeout(timer));
  }, [key, interval, round]);

  const reload = useCallback(() => setRound((round) => round + 1), []);
  return { data: state.data, error: state.key === key ? state.error : undefined, isLoading, reload };
}

/** The width of an element, which charts need to draw sharp lines. */
export function useWidth() {
  const [width, setWidth] = useState(0);
  const observer = useRef<ResizeObserver>(undefined);
  const ref = useCallback((element: HTMLElement | SVGElement | null) => {
    observer.current?.disconnect();
    if (!element) return;
    observer.current = new ResizeObserver(([entry]) => entry && setWidth(entry.contentRect.width));
    observer.current.observe(element);
  }, []);
  return [ref, width] as const;
}

export function useTitle(title: string) {
  useEffect(() => void (document.title = title === "Nova" ? title : `${title} · Nova`), [title]);
}

const themeListeners = new Set<() => void>();
export function useTheme() {
  const theme = useSyncExternalStore(
    (listener) => (themeListeners.add(listener), () => void themeListeners.delete(listener)),
    () => document.documentElement.dataset.theme as "light" | "dark",
  );
  const toggle = () => {
    const next = theme === "dark" ? "light" : "dark";
    document.documentElement.dataset.theme = next;
    try { localStorage.setItem("nova-theme", next); } catch { /* The choice then lasts until the page is closed. */ }
    themeListeners.forEach((listener) => listener());
  };
  return [theme, toggle] as const;
}
