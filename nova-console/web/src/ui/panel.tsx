import {
  useEffect,
  useRef,
  useState,
  type KeyboardEvent,
  type PointerEvent,
} from "react";

/** Room that the page keeps next to a side panel. */
const PAGE_ROOM = 420;

function stored(key: string, first: number) {
  try {
    const saved = Number(localStorage.getItem(key));
    return saved > 0 ? saved : first;
  } catch {
    return first;
  }
}

/** The width of a side panel that people can change. It stays the same on the next visit. */
export function usePanelWidth(
  key: string,
  first: number,
  least = 300,
  most = 960,
) {
  const [width, setWidth] = useState(() => stored(key, first));
  const [room, setRoom] = useState(() => window.innerWidth);
  useEffect(() => {
    const measure = () => setRoom(window.innerWidth);
    window.addEventListener("resize", measure);
    return () => window.removeEventListener("resize", measure);
  }, []);
  useEffect(() => {
    try {
      localStorage.setItem(key, String(Math.round(width)));
    } catch {
      /* Then it is as wide as at first next time. */
    }
  }, [key, width]);
  const upper = Math.max(least, Math.min(most, room - PAGE_ROOM));
  const shown = Math.min(Math.max(width, least), upper);
  return {
    width: shown,
    least,
    most: upper,
    first,
    change: (next: number) => setWidth(Math.min(Math.max(next, least), upper)),
  };
}

type Panel = ReturnType<typeof usePanelWidth>;

/**
 * The inner edge of a side panel, to drag it wider or narrower. Arrow keys work, too, and a double click brings back
 * the first width. `isLeft` is for a panel on the left of the page, whose edge is on its right.
 */
export function PanelEdge({
  panel,
  label,
  isLeft,
  shownFrom = "xl:block",
}: {
  panel: Panel;
  label: string;
  isLeft?: boolean;
  shownFrom?: string;
}) {
  const start = useRef<{ x: number; width: number }>(undefined);
  const [isDragging, setDragging] = useState(false);
  const down = (event: PointerEvent<HTMLDivElement>) => {
    if (event.button !== 0) return;
    event.preventDefault();
    event.currentTarget.setPointerCapture(event.pointerId);
    start.current = { x: event.clientX, width: panel.width };
    setDragging(true);
  };
  const move = (event: PointerEvent<HTMLDivElement>) => {
    if (start.current)
      panel.change(
        start.current.width +
          (event.clientX - start.current.x) * (isLeft ? 1 : -1),
      );
  };
  const up = () => ((start.current = undefined), setDragging(false));
  const key = (event: KeyboardEvent<HTMLDivElement>) => {
    const by = event.shiftKey ? 64 : 16;
    const wider = isLeft ? "ArrowRight" : "ArrowLeft",
      narrower = isLeft ? "ArrowLeft" : "ArrowRight";
    const next = {
      [wider]: panel.width + by,
      [narrower]: panel.width - by,
      Home: panel.most,
      End: panel.least,
    }[event.key];
    if (next === undefined) return;
    event.preventDefault();
    panel.change(next);
  };
  // While dragging, the whole page shows that it resizes, and text isn't selected.
  useEffect(() => {
    if (!isDragging) return;
    document.body.classList.add("cursor-col-resize", "select-none");
    return () =>
      document.body.classList.remove("cursor-col-resize", "select-none");
  }, [isDragging]);
  return (
    <div
      role="separator"
      aria-orientation="vertical"
      aria-label={label}
      aria-valuenow={Math.round(panel.width)}
      aria-valuemin={panel.least}
      aria-valuemax={Math.round(panel.most)}
      tabIndex={0}
      onPointerDown={down}
      onPointerMove={move}
      onPointerUp={up}
      onPointerCancel={up}
      onKeyDown={key}
      onDoubleClick={() => panel.change(panel.first)}
      title="Drag to change the width"
      className={`group absolute inset-y-0 z-10 hidden w-3 cursor-col-resize touch-none focus-visible:outline-none ${isLeft ? "-right-1.5" : "-left-1.5"} ${shownFrom}`}
    >
      <span
        className={`absolute inset-y-0 left-1/2 w-0.5 -translate-x-1/2 transition-colors ${isDragging ? "bg-accent" : "bg-transparent group-hover:bg-line-strong group-focus-visible:bg-accent"}`}
      />
    </div>
  );
}
