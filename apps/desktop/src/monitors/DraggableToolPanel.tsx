import {
  useCallback,
  useEffect,
  useRef,
  useState,
  type PointerEvent as ReactPointerEvent,
  type ReactNode,
} from "react";

type Position = { dx: number; dy: number };

type Props = {
  storageKey: string;
  title: string;
  children: ReactNode;
  className?: string;
  onClose?: () => void;
};

function readPosition(key: string): Position {
  try {
    const raw = localStorage.getItem(`yx.tool-panel.${key}`);
    if (!raw) return { dx: 0, dy: 0 };
    const value = JSON.parse(raw) as Partial<Position>;
    return {
      dx: Number.isFinite(value.dx) ? Number(value.dx) : 0,
      dy: Number.isFinite(value.dy) ? Number(value.dy) : 0,
    };
  } catch {
    return { dx: 0, dy: 0 };
  }
}

/** Shared movable/resizable shell for monitor tool panels.
 *
 * The panel remains anchored inside the monitor so it cannot be lost, while
 * its offset is persisted per tool. `resize: both` is intentionally delegated
 * to the browser instead of adding a second resize implementation.
 */
export function DraggableToolPanel({
  storageKey,
  title,
  children,
  className = "",
  onClose,
}: Props) {
  const panelRef = useRef<HTMLDivElement | null>(null);
  const dragRef = useRef<{
    startX: number;
    startY: number;
    baseX: number;
    baseY: number;
  } | null>(null);
  const [position, setPosition] = useState<Position>(() => readPosition(storageKey));

  useEffect(() => {
    try {
      localStorage.setItem(
        `yx.tool-panel.${storageKey}`,
        JSON.stringify(position),
      );
    } catch {
      // Layout persistence is optional; an unavailable storage must not break
      // editing.
    }
  }, [position, storageKey]);

  const clamp = useCallback((next: Position): Position => {
    const panel = panelRef.current;
    const parent = panel?.parentElement;
    if (!panel || !parent) return next;
    const keep = 32;
    const maxX = Math.max(0, (parent.clientWidth + panel.offsetWidth) / 2 - keep);
    const minY = Math.min(0, parent.clientHeight - panel.offsetHeight - keep - 10);
    const maxY = Math.max(0, panel.offsetHeight - keep);
    return {
      dx: Math.max(-maxX, Math.min(maxX, next.dx)),
      dy: Math.max(minY, Math.min(maxY, next.dy)),
    };
  }, []);

  function onPointerDown(e: ReactPointerEvent<HTMLDivElement>) {
    if ((e.target as HTMLElement).closest("button, input, select, textarea")) return;
    e.preventDefault();
    e.stopPropagation();
    dragRef.current = {
      startX: e.clientX,
      startY: e.clientY,
      baseX: position.dx,
      baseY: position.dy,
    };
    e.currentTarget.setPointerCapture(e.pointerId);
  }

  function onPointerMove(e: ReactPointerEvent<HTMLDivElement>) {
    const drag = dragRef.current;
    if (!drag) return;
    setPosition(
      clamp({
        dx: drag.baseX + e.clientX - drag.startX,
        dy: drag.baseY + e.clientY - drag.startY,
      }),
    );
  }

  function onPointerEnd(e: ReactPointerEvent<HTMLDivElement>) {
    dragRef.current = null;
    try {
      e.currentTarget.releasePointerCapture(e.pointerId);
    } catch {
      // Pointer capture may already have been released by the browser.
    }
  }

  return (
    <div
      ref={panelRef}
      className={`magic-panel draggable-tool-panel ${className}`}
      style={{
        transform: `translateX(calc(-50% + ${position.dx}px)) translateY(${position.dy}px)`,
      }}
      onPointerDown={(e) => e.stopPropagation()}
      onWheel={(e) => e.stopPropagation()}
      onDoubleClick={(e) => e.stopPropagation()}
    >
      <div
        className="draggable-tool-panel-head"
        onPointerDown={onPointerDown}
        onPointerMove={onPointerMove}
        onPointerUp={onPointerEnd}
        onPointerCancel={onPointerEnd}
        onDoubleClick={() => setPosition({ dx: 0, dy: 0 })}
        title="Drag to move this tool panel. Double-click to reset."
      >
        <span className="draggable-tool-panel-grip" aria-hidden>
          ::
        </span>
        <span className="draggable-tool-panel-title">{title}</span>
        <span className="draggable-tool-panel-hint">drag · resize</span>
        {onClose ? (
          <button
            type="button"
            className="draggable-tool-panel-close"
            onClick={onClose}
            aria-label={`Close ${title}`}
            title={`Close ${title}`}
          >
            Close
          </button>
        ) : null}
      </div>
      {children}
    </div>
  );
}
