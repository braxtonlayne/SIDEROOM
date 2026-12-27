import { useCallback, useEffect, useRef, type RefObject } from 'react';

/** Q77: one stack for Modal, Drawer, Menu, Popover and an open Select list. Only the topmost handles Escape and Tab. */
export const FOCUSABLE =
  'a[href], button:not([disabled]), input:not([disabled]):not([type="hidden"]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])';

interface StackEntry {
  id: symbol;
  lock: boolean;
  /** Leaves Tab to the overlay below: its focus trap stays on while this one is on top. */
  passTab: boolean;
}

const stack: StackEntry[] = [];
let savedOverflow: string | null = null;

function push(entry: StackEntry): void {
  const wasLocked = stack.some((e) => e.lock);
  stack.push(entry);
  if (entry.lock && !wasLocked) {
    savedOverflow = document.body.style.overflow;
    document.body.style.overflow = 'hidden';
  }
}

function pop(id: symbol): void {
  const i = stack.findIndex((e) => e.id === id);
  if (i < 0) return;
  const [removed] = stack.splice(i, 1);
  if (removed?.lock && !stack.some((e) => e.lock)) {
    document.body.style.overflow = savedOverflow ?? '';
    savedOverflow = null;
  }
}

export interface OverlayStackOptions {
  open: boolean;
  /** Lock body scroll while this overlay is open (modals and drawers, not menus). */
  lockScroll?: boolean;
  /** Called on Escape while this overlay is topmost. Omit when the overlay handles Escape itself. */
  onEscape?: () => void;
  /** For a list whose focus stays in its control (Select): the dialog under it keeps trapping Tab. */
  passTab?: boolean;
}

export interface OverlayStackHandle {
  /** True when this overlay is the topmost open overlay; for Tab, overlays that pass Tab on are skipped. */
  isTopmost: (forTab?: boolean) => boolean;
}

/** Registers an open overlay on the shared stack and routes Escape to the topmost one only. */
export function useOverlayStack({
  open,
  lockScroll = false,
  onEscape,
  passTab = false,
}: OverlayStackOptions): OverlayStackHandle {
  const id = useRef<symbol>(Symbol('overlay'));
  const escRef = useRef(onEscape);
  escRef.current = onEscape;
  const isTopmost = useCallback((forTab = false) => {
    for (let i = stack.length - 1; i >= 0; i--) {
      const entry = stack[i]!;
      if (forTab && entry.passTab) continue;
      return entry.id === id.current;
    }
    return false;
  }, []);

  useEffect(() => {
    if (!open) return;
    const entryId = id.current;
    push({ id: entryId, lock: lockScroll, passTab });
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== 'Escape' || !escRef.current || !isTopmost()) return;
      e.stopPropagation();
      escRef.current();
    };
    document.addEventListener('keydown', onKey, true);
    return () => {
      document.removeEventListener('keydown', onKey, true);
      pop(entryId);
    };
  }, [open, lockScroll, passTab, isTopmost]);

  return { isTopmost };
}

const FIELD =
  'input:not([disabled]):not([type="hidden"]):not([hidden]), textarea:not([disabled]):not([hidden]), select:not([disabled]):not([hidden]), [contenteditable]:not([contenteditable="false"])';

function isHidden(el: HTMLElement): boolean {
  return !!el.closest('[hidden]') || el.getAttribute('aria-hidden') === 'true';
}

/** D-1021: the control that asked for focus. The one React already focused (`autoFocus`) wins, else `[autofocus]`. */
function askedForFocus(container: HTMLElement | null | undefined): HTMLElement | null {
  if (!container) return null;
  const active = document.activeElement as HTMLElement | null;
  if (
    active &&
    active !== container &&
    container.contains(active) &&
    !active.hasAttribute('data-sr-close')
  ) {
    return active;
  }
  return container.querySelector<HTMLElement>('[autofocus]');
}

function firstNonClose(container: HTMLElement | null | undefined): HTMLElement | null {
  if (!container) return null;
  for (const el of container.querySelectorAll<HTMLElement>(FOCUSABLE)) {
    if (!el.hasAttribute('data-sr-close') && !isHidden(el)) return el;
  }
  return null;
}

export interface FocusTrapOptions {
  open: boolean;
  containerRef: RefObject<HTMLElement | null>;
  isTopmost: (forTab?: boolean) => boolean;
  /** Element to focus on open; defaults to `[data-autofocus]`, the first focusable, else the container. */
  initialFocusRef?: RefObject<HTMLElement | null>;
  /**
   * D-1021 (Modal): focus goes to what the dialog asked for, else its first field, else its first control that is not
   * the `[data-sr-close]` button, else Close. Off (Drawer), the old order holds: `[data-autofocus]`, first focusable.
   */
  preferFields?: boolean;
}

/** Moves focus into an overlay on open, wraps Tab inside it, and restores focus on close. */
export function useFocusTrap({
  open,
  containerRef,
  isTopmost,
  initialFocusRef,
  preferFields = false,
}: FocusTrapOptions): void {
  useEffect(() => {
    if (!open) return;
    const container = containerRef.current;
    const previouslyFocused = document.activeElement as HTMLElement | null;
    const target =
      initialFocusRef?.current ??
      // One query per priority: a selector list returns the first match in document order, so the header's close
      // button would beat a later `[data-autofocus]` field.
      (preferFields ? askedForFocus(container) : null) ??
      container?.querySelector<HTMLElement>('[data-autofocus]') ??
      (preferFields ? container?.querySelector<HTMLElement>(FIELD) : null) ??
      (preferFields ? firstNonClose(container) : null) ??
      container?.querySelector<HTMLElement>(FOCUSABLE) ??
      container;
    target?.focus();

    const onKey = (e: KeyboardEvent) => {
      const el = containerRef.current;
      if (e.key !== 'Tab' || !el || !isTopmost(true)) return;
      // Tab never stops on tabindex="-1" (a Select's chevron), so it must not count as the first or last stop.
      const items = Array.from(el.querySelectorAll<HTMLElement>(FOCUSABLE)).filter(
        (item) => item.getAttribute('tabindex') !== '-1',
      );
      if (items.length === 0) {
        e.preventDefault();
        el.focus();
        return;
      }
      const first = items[0]!;
      const last = items[items.length - 1]!;
      const active = document.activeElement;
      if (e.shiftKey && (active === first || active === el)) {
        e.preventDefault();
        last.focus();
      } else if (!e.shiftKey && active === last) {
        e.preventDefault();
        first.focus();
      } else if (!el.contains(active)) {
        e.preventDefault();
        first.focus();
      }
    };
    document.addEventListener('keydown', onKey, true);
    return () => {
      document.removeEventListener('keydown', onKey, true);
      previouslyFocused?.focus?.();
    };
    // initialFocusRef is read once on open.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open]);
}
