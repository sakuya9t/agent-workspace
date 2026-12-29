import { PointerEvent as ReactPointerEvent, ReactNode, useEffect, useRef, useState } from "react";

/** Moving this far (px) makes a press a drag, or scrolling when it's a finger. */
const SLOP = 6;
/** How long a finger rests on an item to pick it up. */
const HOLD_MS = 450;
/** A drag this close (px) to the edge of the scrolled view scrolls it… */
const EDGE = 36;
/** …by this much per frame. */
const SCROLL_STEP = 7;

interface Props {
  className: string;
  items: { id: string; node: ReactNode }[];
  /** `id` was dropped right before `before`; `null` is the end of the list. */
  onMove: (id: string, before: string | null) => void;
}

/**
 * A list whose items can be dragged into another order. The mouse picks an item
 * up by moving it. A finger does by resting on it, because moving at once
 * scrolls. Escape puts it back.
 *
 * Pointer events rather than HTML drag and drop, which not every phone browser
 * starts from a touch. Everything about the list is read from the DOM while an
 * item is held: the list may be re-rendered meanwhile, with other items in it.
 */
export function ReorderList({ className, items, onMove }: Props) {
  const box = useRef<HTMLDivElement>(null);
  const holding = useRef(false);
  /** Ends the press that is going on, if any. */
  const end = useRef<(() => void) | null>(null);
  /** Where the held item would go; null while that is where it already is. */
  const [target, setTarget] = useState<{ before: string | null } | null>(null);

  useEffect(() => {
    // A held item moves, the list under it doesn't scroll. React's own touch
    // listeners are passive and can't prevent that.
    const el = box.current!;
    const keepStill = (e: TouchEvent) => {
      if (holding.current) e.preventDefault();
    };
    el.addEventListener("touchmove", keepStill, { passive: false });
    return () => {
      el.removeEventListener("touchmove", keepStill);
      end.current?.();
    };
  }, []);

  const press = (e: ReactPointerEvent<HTMLDivElement>) => {
    const list = box.current!;
    const at = e.target as Element;
    const slots = () => [...list.children] as HTMLElement[];
    const slot = slots().find((s) => s.contains(at));
    if (!slot || e.button !== 0 || !e.isPrimary || at.closest("button, .info-pop")) return;
    if (slots().length < 2) return;

    const mouse = e.pointerType === "mouse";
    const view = list.closest<HTMLElement>(".panel-body")!;
    const start = { x: e.clientX, y: e.clientY, scroll: 0 };
    let y = e.clientY;
    let frame = 0;
    let to: { before: string | null } | null = null;

    const aim = () => {
      const next = slots().find((s) => {
        const r = s.getBoundingClientRect();
        return s !== slot && y < r.top + r.height / 2;
      });
      const before = next?.dataset.id ?? null;
      const stays = before === ((slot.nextElementSibling as HTMLElement | null)?.dataset.id ?? null);
      if (stays ? to : to?.before !== before) {
        to = stays ? null : { before };
        setTarget(to);
      }
    };

    // Follows the pointer frame by frame: the list also moves by scrolling.
    const follow = () => {
      if (!slot.isConnected) return finish(false);
      const seen = view.getBoundingClientRect();
      const all = list.getBoundingClientRect();
      if (y < seen.top + EDGE && all.top < seen.top) view.scrollTop -= SCROLL_STEP;
      if (y > seen.bottom - EDGE && all.bottom > seen.bottom) view.scrollTop += SCROLL_STEP;
      aim();

      // Not past the ends of the list, which would also make it scroll on.
      const top = list.offsetTop - slot.offsetTop;
      const bottom = top + list.offsetHeight - slot.offsetHeight;
      const moved = y - start.y + view.scrollTop - start.scroll;
      slot.style.transform = `translateY(${Math.max(top, Math.min(bottom, moved))}px)`;
      frame = requestAnimationFrame(follow);
    };

    const pickUp = () => {
      holding.current = true;
      start.scroll = view.scrollTop;
      document.body.classList.add("reordering");
      slot.classList.add("held");
      if (!mouse) navigator.vibrate?.(8);
      // Letting go is not a click on the row, not even after Escape.
      const swallow = (ev: MouseEvent) => {
        ev.stopPropagation();
        ev.preventDefault();
      };
      const release = () => setTimeout(() => window.removeEventListener("click", swallow, true));
      window.addEventListener("click", swallow, true);
      window.addEventListener("pointerup", release, { once: true });
      window.addEventListener("pointercancel", release, { once: true });
      follow();
    };
    const timer = mouse ? undefined : setTimeout(pickUp, HOLD_MS);

    const onPointerMove = (ev: PointerEvent) => {
      if (ev.pointerId !== e.pointerId) return;
      if (mouse && !ev.buttons) return finish(false); // let go where we couldn't see it
      y = ev.clientY;
      if (holding.current || Math.hypot(ev.clientX - start.x, y - start.y) < SLOP) return;
      if (mouse) pickUp();
      else finish(false);
    };
    const onPointerUp = (ev: PointerEvent) => {
      if (ev.pointerId !== e.pointerId) return;
      y = ev.clientY;
      if (holding.current) aim(); // since the last frame it may have moved on
      finish(true);
    };
    const onPointerCancel = (ev: PointerEvent) => {
      if (ev.pointerId === e.pointerId) finish(false);
    };
    const onKeyDown = (ev: KeyboardEvent) => {
      if (ev.key !== "Escape" || !holding.current) return;
      ev.preventDefault();
      ev.stopPropagation();
      finish(false);
    };

    const finish = (drop: boolean) => {
      clearTimeout(timer);
      cancelAnimationFrame(frame);
      window.removeEventListener("pointermove", onPointerMove);
      window.removeEventListener("pointerup", onPointerUp);
      window.removeEventListener("pointercancel", onPointerCancel);
      window.removeEventListener("keydown", onKeyDown, true);
      end.current = null;
      if (!holding.current) return;
      holding.current = false;
      document.body.classList.remove("reordering");
      slot.classList.remove("held");
      slot.style.transform = "";
      setTarget(null);
      if (drop && to) onMove(slot.dataset.id!, to.before);
    };

    end.current?.();
    end.current = () => finish(false);
    window.addEventListener("pointermove", onPointerMove);
    window.addEventListener("pointerup", onPointerUp);
    window.addEventListener("pointercancel", onPointerCancel);
    window.addEventListener("keydown", onKeyDown, true);
  };

  return (
    <div
      ref={box}
      className={className + " reorder-list"}
      onPointerDown={press}
      // What a long press opens on some touch screens.
      onContextMenu={(e) => holding.current && e.preventDefault()}
    >
      {items.map(({ id, node }, i) => (
        <div
          key={id}
          data-id={id}
          data-drop={
            target?.before === id
              ? "before"
              : target?.before === null && i === items.length - 1
                ? "after"
                : undefined
          }
        >
          {node}
        </div>
      ))}
    </div>
  );
}
