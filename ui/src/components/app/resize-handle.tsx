"use client";

import * as React from "react";
import { cn } from "@/lib/utils";

/** Width persisted per key, clamped to [min, max()] and re-clamped when the window resizes. */
export function usePersistedWidth(key: string, initial: number, min: number, max: () => number) {
  const [width, setWidth] = React.useState(initial);
  const maxRef = React.useRef(max);
  React.useEffect(() => {
    maxRef.current = max;
  });

  React.useEffect(() => {
    const saved = Number(localStorage.getItem(key));
    if (Number.isFinite(saved) && saved > 0) setWidth(Math.min(Math.max(saved, min), maxRef.current()));
    const onResize = () => setWidth((w) => Math.min(Math.max(w, min), maxRef.current()));
    window.addEventListener("resize", onResize);
    return () => window.removeEventListener("resize", onResize);
  }, [key, min]);

  const set = React.useCallback(
    (w: number) => {
      const v = Math.round(Math.min(Math.max(w, min), maxRef.current()));
      setWidth(v);
      localStorage.setItem(key, String(v));
    },
    [key, min],
  );
  const reset = React.useCallback(() => {
    localStorage.removeItem(key);
    setWidth(Math.min(Math.max(initial, min), maxRef.current()));
  }, [key, initial, min]);
  return [width, set, reset] as const;
}

type Props = {
  /** Which edge of the resized panel the handle sits on. "right" grows when dragged right. */
  side: "left" | "right";
  width: number;
  onResize: (w: number) => void;
  onReset: () => void;
  onDragChange?: (dragging: boolean) => void;
  label: string;
  className?: string;
};

/**
 * A 1px hairline with an 9px hit area. Pointer capture keeps the drag going over the native
 * browser view; arrow keys resize by 16px (shift: 64px); double-click resets.
 */
export function ResizeHandle({ side, width, onResize, onReset, onDragChange, label, className }: Props) {
  const [dragging, setDragging] = React.useState(false);
  const start = React.useRef({ x: 0, w: 0 });

  const setDrag = (d: boolean) => {
    setDragging(d);
    onDragChange?.(d);
    document.body.style.cursor = d ? "col-resize" : "";
    document.body.style.userSelect = d ? "none" : "";
  };

  return (
    <div
      role="separator"
      aria-orientation="vertical"
      aria-label={label}
      aria-valuenow={width}
      tabIndex={0}
      onPointerDown={(e) => {
        if (e.button !== 0) return;
        e.preventDefault();
        (e.currentTarget as HTMLElement).setPointerCapture(e.pointerId);
        start.current = { x: e.clientX, w: width };
        setDrag(true);
      }}
      onPointerMove={(e) => {
        if (!dragging) return;
        const dx = e.clientX - start.current.x;
        onResize(start.current.w + (side === "right" ? dx : -dx));
      }}
      onPointerUp={() => dragging && setDrag(false)}
      onPointerCancel={() => dragging && setDrag(false)}
      onDoubleClick={onReset}
      onKeyDown={(e) => {
        const step = e.shiftKey ? 64 : 16;
        const grow = side === "right" ? "ArrowRight" : "ArrowLeft";
        const shrink = side === "right" ? "ArrowLeft" : "ArrowRight";
        if (e.key === grow) { e.preventDefault(); onResize(width + step); }
        else if (e.key === shrink) { e.preventDefault(); onResize(width - step); }
        else if (e.key === "Enter") { e.preventDefault(); onReset(); }
      }}
      title="Drag to resize · double-click to reset"
      className={cn(
        "group absolute inset-y-0 z-20 w-[9px] cursor-col-resize touch-none outline-none",
        side === "right" ? "-right-[5px]" : "-left-[5px]",
        className,
      )}
    >
      <span
        className={cn(
          "absolute inset-y-0 left-1/2 w-px -translate-x-1/2 bg-white/[0.06] transition-[background-color,width] duration-150",
          "group-hover:w-[2px] group-hover:bg-brand/60 group-focus-visible:w-[2px] group-focus-visible:bg-brand",
          dragging && "w-[2px] bg-brand",
        )}
      />
    </div>
  );
}
