import { useCallback, useEffect, useRef, type RefObject } from "react";

/**
 * Radix HoverCard 1.2.1 closes as soon as the pointer leaves its trigger, so a
 * diagonal move from a wide anchor into the card crosses other rows and loses
 * the surface. Radix Tooltip owns this safe-polygon behaviour; this hook gives
 * the same ownership to our HoverCard surface without changing its visuals,
 * portal or dismiss semantics.
 *
 * One owner at a time is global: while a card is open, another card on the
 * pointer's path cannot take over. The open card releases ownership when the
 * pointer leaves the anchor/card corridor, on Escape, on an outside press or
 * when it unmounts.
 */

export interface HoverPoint {
  x: number;
  y: number;
}

export interface HoverRect {
  left: number;
  top: number;
  right: number;
  bottom: number;
}

const TRANSIT_PADDING = 2;

/** Convex hull of both rects: the corridor the pointer may cross safely. */
export function hoverCardTransitPolygon(
  anchor: HoverRect,
  content: HoverRect,
  padding = TRANSIT_PADDING,
): HoverPoint[] {
  const points: HoverPoint[] = [];
  for (const rect of [anchor, content]) {
    const left = rect.left - padding;
    const right = rect.right + padding;
    const top = rect.top - padding;
    const bottom = rect.bottom + padding;
    points.push(
      { x: left, y: top },
      { x: right, y: top },
      { x: right, y: bottom },
      { x: left, y: bottom },
    );
  }
  return convexHull(points);
}

export function isPointInHoverCardTransit(
  point: HoverPoint,
  anchor: HoverRect | null,
  content: HoverRect | null,
  padding = TRANSIT_PADDING,
): boolean {
  if (!anchor || !content) return false;
  return isPointInPolygon(point, hoverCardTransitPolygon(anchor, content, padding));
}

/** Point-in-corridor check for a polygon cached outside the pointer callback. */
export function isPointInHoverCardTransitPolygon(point: HoverPoint, polygon: HoverPoint[]): boolean {
  return isPointInPolygon(point, polygon);
}

interface ActiveHoverOwner {
  id: symbol;
  close: () => void;
}

let activeOwner: ActiveHoverOwner | null = null;

function claimHoverCardOwner(id: symbol, close: () => void, displace: boolean): boolean {
  if (activeOwner !== null && activeOwner.id !== id) {
    if (!displace) return false;
    const previous = activeOwner;
    activeOwner = null;
    // An intentional keyboard focus moves the hover surface even when the
    // previous card never had focus and therefore receives no blur.
    previous.close();
  }
  activeOwner = { id, close };
  return true;
}

function releaseHoverCardOwner(id: symbol): void {
  if (activeOwner?.id === id) activeOwner = null;
}

interface UseHoverCardTransitOptions {
  open: boolean;
  setOpen: (open: boolean) => void;
  anchorRef: RefObject<HTMLElement | null>;
  contentRef: RefObject<HTMLElement | null>;
  /** Pointer-origin guard evaluated before a hover open is applied. */
  allowOpen?: () => boolean;
  /** A keyboard focus moves ownership even when another pointer card is open. */
  isKeyboardRequest?: () => boolean;
}

export function useHoverCardTransit({
  open,
  setOpen,
  anchorRef,
  contentRef,
  allowOpen,
  isKeyboardRequest,
}: UseHoverCardTransitOptions) {
  const ownerRef = useRef<symbol>(Symbol("hover-card"));
  const pointerRef = useRef<HoverPoint | null>(null);
  const keyboardOwnerRef = useRef(false);
  const focusWithinRef = useRef(false);
  const openRef = useRef(open);
  const transitPolygonRef = useRef<HoverPoint[] | null>(null);
  useEffect(() => {
    openRef.current = open;
  }, [open]);

  const readTransitPolygon = useCallback(() => {
    const anchor = anchorRef.current?.getBoundingClientRect() ?? null;
    const content = contentRef.current?.getBoundingClientRect() ?? null;
    return anchor && content ? hoverCardTransitPolygon(anchor, content) : null;
  }, [anchorRef, contentRef]);

  const close = useCallback(() => {
    openRef.current = false;
    keyboardOwnerRef.current = false;
    focusWithinRef.current = false;
    releaseHoverCardOwner(ownerRef.current);
    setOpen(false);
  }, [setOpen]);

  const requestOpenChange = useCallback(
    (next: boolean) => {
      if (next) {
        if (openRef.current) return;
        const keyboardRequest = isKeyboardRequest?.() ?? false;
        if (!claimHoverCardOwner(ownerRef.current, close, keyboardRequest)) return;
        if (allowOpen && !allowOpen()) {
          releaseHoverCardOwner(ownerRef.current);
          return;
        }
        keyboardOwnerRef.current = keyboardRequest;
        if (keyboardRequest) focusWithinRef.current = true;
        openRef.current = true;
        setOpen(true);
        return;
      }
      // A keyboard-owned card answers to its own focus, not to pointer moves
      // elsewhere. Focus departure closes it through `noteFocusLost`; Escape
      // and an outside press close it directly.
      if (keyboardOwnerRef.current) {
        if (focusWithinRef.current) return;
        close();
        return;
      }
      const point = pointerRef.current;
      const polygon = readTransitPolygon();
      transitPolygonRef.current = polygon;
      if (point && polygon && isPointInHoverCardTransitPolygon(point, polygon)) return;
      close();
    },
    [allowOpen, close, isKeyboardRequest, readTransitPolygon, setOpen],
  );

  const trackPointer = useCallback((event: { clientX: number; clientY: number }) => {
    pointerRef.current = { x: event.clientX, y: event.clientY };
  }, []);

  const noteKeyboard = useCallback(() => {
    focusWithinRef.current = true;
    if (openRef.current) keyboardOwnerRef.current = true;
  }, []);

  const noteFocusLost = useCallback(() => {
    focusWithinRef.current = false;
    if (keyboardOwnerRef.current) close();
  }, [close]);

  useEffect(() => {
    if (!open) return;
    // The corridor is cached for pointer moves; invalidate it only when the
    // anchor or the card can have moved or resized.
    transitPolygonRef.current = null;
    const invalidate = () => {
      transitPolygonRef.current = null;
    };
    const handlePointerMove = (event: PointerEvent) => {
      trackPointer(event);
      if (keyboardOwnerRef.current && focusWithinRef.current) return;
      const point = pointerRef.current;
      if (!point) return;
      const target = event.target;
      const anchor = anchorRef.current;
      const content = contentRef.current;
      if (target instanceof Node && (anchor?.contains(target) || content?.contains(target))) return;
      let polygon = transitPolygonRef.current;
      if (!polygon) {
        polygon = readTransitPolygon();
        transitPolygonRef.current = polygon;
      }
      if (polygon && isPointInHoverCardTransitPolygon(point, polygon)) return;
      close();
    };
    const handlePointerDown = (event: PointerEvent) => {
      const target = event.target;
      if (target instanceof Node && (anchorRef.current?.contains(target) || contentRef.current?.contains(target))) return;
      close();
    };
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") close();
    };
    window.addEventListener("resize", invalidate);
    window.addEventListener("scroll", invalidate, true);
    let observer: ResizeObserver | null = null;
    if (typeof ResizeObserver !== "undefined" && contentRef.current) {
      observer = new ResizeObserver(invalidate);
      observer.observe(contentRef.current);
    }
    document.addEventListener("pointermove", handlePointerMove, true);
    document.addEventListener("pointerdown", handlePointerDown, true);
    document.addEventListener("keydown", handleKeyDown, true);
    return () => {
      window.removeEventListener("resize", invalidate);
      window.removeEventListener("scroll", invalidate, true);
      observer?.disconnect();
      document.removeEventListener("pointermove", handlePointerMove, true);
      document.removeEventListener("pointerdown", handlePointerDown, true);
      document.removeEventListener("keydown", handleKeyDown, true);
    };
  }, [anchorRef, close, contentRef, open, readTransitPolygon, trackPointer]);

  useEffect(() => () => releaseHoverCardOwner(ownerRef.current), []);

  return { close, noteFocusLost, noteKeyboard, onOpenChange: requestOpenChange, trackPointer };
}

function convexHull(points: HoverPoint[]): HoverPoint[] {
  const sorted = [...points].sort((left, right) => left.x - right.x || left.y - right.y);
  if (sorted.length <= 2) return sorted;

  const cross = (origin: HoverPoint, a: HoverPoint, b: HoverPoint) =>
    (a.x - origin.x) * (b.y - origin.y) - (a.y - origin.y) * (b.x - origin.x);

  const lower: HoverPoint[] = [];
  for (const point of sorted) {
    while (lower.length >= 2 && cross(lower[lower.length - 2]!, lower[lower.length - 1]!, point) <= 0) {
      lower.pop();
    }
    lower.push(point);
  }
  const upper: HoverPoint[] = [];
  for (let index = sorted.length - 1; index >= 0; index -= 1) {
    const point = sorted[index]!;
    while (upper.length >= 2 && cross(upper[upper.length - 2]!, upper[upper.length - 1]!, point) <= 0) {
      upper.pop();
    }
    upper.push(point);
  }
  lower.pop();
  upper.pop();
  return [...lower, ...upper];
}

function isPointInPolygon(point: HoverPoint, polygon: HoverPoint[]): boolean {
  if (polygon.length < 3) return false;
  let inside = false;
  for (let index = 0, previous = polygon.length - 1; index < polygon.length; previous = index, index += 1) {
    const currentPoint = polygon[index]!;
    const previousPoint = polygon[previous]!;
    const intersects =
      currentPoint.y > point.y !== previousPoint.y > point.y &&
      point.x <
        ((previousPoint.x - currentPoint.x) * (point.y - currentPoint.y)) /
          (previousPoint.y - currentPoint.y) +
          currentPoint.x;
    if (intersects) inside = !inside;
  }
  return inside;
}
