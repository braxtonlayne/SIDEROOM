/**
 * MUS-SKN-001 x UTL-DEV-001 (integration, wave 34): bind wave 32's real tools to the skins' extras.
 *
 * The Pastel Study Deck (and any later skin that calls `useSkinExtras()`) shows a focus timer and a notes pad.
 * Here they become the shared ones the utility drawer uses: the same `pomodoro` timer (`useFocusTimer`), and the
 * member's end-to-end encrypted scratchpad (`useNotes`). The pad edits the newest note, the one the drawer's Notes
 * tool opens first, and creates one when the scratchpad is empty. Typing is kept locally and saved after a short
 * pause (and when the pad goes away), the way the drawer's editor saves.
 *
 * Until the member has set up the scratchpad's key (or while it cannot be reached), the pad falls back to the
 * in-memory pad for this tab and says so; nothing is ever written in plain text.
 *
 * `PlayerHost` loads this module lazily once, so the notes store and its crypto are not in the player's first
 * chunk; the extras remount when the binding arrives.
 */
import { useCallback, useEffect, useRef, useState } from 'react';
import { useNotes } from '../tools/notes/useNotes';
import type { NotesStore } from '../tools/notes/notesStore';
import { useFocusTimer } from '../tools/timers/useFocusTimer';
import {
  DEFAULT_SKIN_EXTRAS,
  registerSkinExtras,
  type SkinFocusTimer,
  type SkinNotes,
} from './skins/backdrop/extras';

/** Same pause as the drawer's Notes editor. */
export const SKIN_NOTES_SAVE_MS = 800;

export function useSkinFocusTimer(): SkinFocusTimer {
  const f = useFocusTimer('pomodoro');
  return {
    clock: f.clock,
    running: f.running,
    progress: f.progress,
    segment: f.state.segment,
    toggle: f.toggle,
    reset: f.reset,
    skip: f.skip,
  };
}

/** The note the pad edits, per store, so it stays the same note while the tab is open. */
const chosen = new WeakMap<NotesStore, string>();

export function useSkinNotes(): SkinNotes {
  const { state, store } = useNotes();
  const memory = DEFAULT_SKIN_EXTRAS.useNotes();
  const ready = state.status === 'ready' && store !== null;

  let noteId = store ? chosen.get(store) : undefined;
  if (store && ready && (!noteId || !state.notes.some((n) => n.id === noteId))) {
    noteId = state.notes[0]?.id;
    if (noteId) chosen.set(store, noteId);
  }
  const note = state.notes.find((n) => n.id === noteId) ?? null;

  const [draft, setDraft] = useState<string | null>(null);
  const pending = useRef<{ text: string; timer: ReturnType<typeof setTimeout> } | null>(null);
  const creating = useRef<Promise<string | null> | null>(null);
  /** The note and version the draft was started from; a save of the draft names them. */
  const base = useRef<{ id: string; version: number } | null>(null);
  /** The last save still on its way, for a lock that has to wait for it. */
  const sending = useRef<Promise<unknown> | null>(null);

  const track = useCallback((save: Promise<unknown>) => {
    const mine: Promise<unknown> = Promise.resolve(save).finally(() => {
      if (sending.current === mine) sending.current = null;
    });
    sending.current = mine;
  }, []);

  const flush = useCallback(() => {
    const p = pending.current;
    if (!p || !store) return;
    clearTimeout(p.timer);
    pending.current = null;
    const text = p.text;
    const id = chosen.get(store);
    if (id) {
      track(store.save(id, text, base.current?.id === id ? base.current.version : 0));
      return;
    }
    // The scratchpad is empty: the first save creates the note the pad keeps editing. A later save made while
    // that is in flight waits for it and then saves its own text into the new note.
    if (!creating.current) {
      creating.current = store.create(text).then((newId) => {
        if (newId) chosen.set(store, newId);
        return newId;
      });
      track(creating.current);
      return;
    }
    track(creating.current.then((newId) => (newId ? store.save(newId, text) : false)));
  }, [store, track]);

  // Save what is still waiting when the pad goes away (a skin change, the player closing).
  useEffect(() => flush, [flush]);

  // Locking asks for the text still waiting here; a pad that goes away stays registered until its save is done.
  useEffect(() => {
    if (!store) return;
    const off = store.hold(() => {
      flush();
      return sending.current;
    });
    return () => {
      flush();
      void (sending.current ?? Promise.resolve()).finally(off);
    };
  }, [store, flush]);

  // Another device's version replaced the note under the draft: the pad follows its own text to the conflict copy.
  useEffect(() => {
    const from = base.current;
    if (!store || !note || draft === null || from?.id !== note.id) return;
    if (from.version === (note.replaced ?? 0)) return;
    // Text already handed to the store is its to keep; only what is still waiting is sent from here.
    const waiting = pending.current;
    if (waiting) clearTimeout(waiting.timer);
    pending.current = null;
    const copy = note.movedTo;
    if (copy) chosen.set(store, copy);
    if (copy && waiting) {
      base.current = { id: copy, version: 0 };
      void store.save(copy, waiting.text, 0);
      return;
    }
    // With no copy to move to, the store makes one for this text.
    if (waiting) void store.save(from.id, waiting.text, from.version);
    base.current = null;
    setDraft(null);
  }, [store, note, draft]);

  // Drop the local draft once the store holds the same text (or another note was chosen).
  useEffect(() => {
    if (pending.current === null && draft !== null && note && note.text === draft) setDraft(null);
  }, [note, draft]);

  const setText = useCallback(
    (text: string) => {
      const id = store ? chosen.get(store) : undefined;
      if (id && (draft === null || base.current?.id !== id)) {
        const version = store?.getState().notes.find((n) => n.id === id)?.replaced ?? 0;
        base.current = { id, version };
      }
      setDraft(text);
      if (pending.current) clearTimeout(pending.current.timer);
      pending.current = { text, timer: setTimeout(flush, SKIN_NOTES_SAVE_MS) };
    },
    [store, draft, flush],
  );

  if (state.status === 'loading' && store) {
    return { status: 'loading', text: '', setText: () => undefined, persistent: true };
  }
  if (!ready) return memory;
  return { status: 'ready', text: draft ?? note?.text ?? '', setText, persistent: true };
}

let unbind: (() => void) | null = null;

/** Bind once; later calls do nothing. Returns the unbinder (tests). */
export function wireSkinTools(): () => void {
  if (!unbind) {
    const off = registerSkinExtras({ useFocusTimer: useSkinFocusTimer, useNotes: useSkinNotes });
    unbind = () => {
      off();
      unbind = null;
    };
  }
  return unbind;
}
