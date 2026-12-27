/**
 * UTL-DEV-001: the editor when another device changed the open note, and when it is left mid-pause.
 */
import { act, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import NotesTool from '../notes/NotesTool';
import type { Note, NotesState, NotesStore } from '../notes/notesStore';

const note = (id: string, text: string, extra: Partial<Note> = {}): Note => ({
  id,
  text,
  revision: 1,
  updatedAt: '',
  unreadable: false,
  ...extra,
});

function fakeNotes(notes: Note[]) {
  let state: NotesState = {
    status: 'ready',
    notes,
    remoteCount: notes.length,
    bundle: null,
    problem: null,
  };
  const subs = new Set<() => void>();
  const save = vi.fn(async () => true);
  const store = {
    hold: () => () => undefined,
    getState: () => state,
    subscribe: (f: () => void) => {
      subs.add(f);
      return () => subs.delete(f);
    },
    save,
  } as unknown as NotesStore;
  return {
    store,
    save,
    set(next: Note[]) {
      state = { ...state, notes: next };
      subs.forEach((f) => f());
    },
  };
}

let current: ReturnType<typeof fakeNotes> | null = null;
vi.mock('../notes/useNotes', async () => {
  const { useSyncExternalStore } = await import('react');
  return {
    useNotes: () => {
      const f = current!;
      const state = useSyncExternalStore(f.store.subscribe, f.store.getState, f.store.getState);
      return { state, store: f.store };
    },
  };
});

const box = () => screen.getByRole('textbox', { name: 'Note' }) as HTMLTextAreaElement;

afterEach(() => vi.useRealTimers());

describe('notes editor', () => {
  it('moves the typing to the copy when the note is replaced, and never saves over it', async () => {
    vi.useFakeTimers();
    current = fakeNotes([note('n1', 'Old')]);
    render(<NotesTool />);
    fireEvent.change(box(), { target: { value: 'Old, typed here' } });

    await act(async () => {
      current!.set([
        note('n1', 'Theirs', { revision: 2, replaced: 1, movedTo: 'c1' }),
        note('c1', 'Old, typed'),
      ]);
    });
    expect(box().value).toBe('Old, typed here');
    expect(screen.getByRole('alert').textContent).toContain('another device');

    fireEvent.change(box(), { target: { value: 'Old, typed here too' } });
    await act(async () => {
      vi.advanceTimersByTime(900);
    });
    expect(current.save).toHaveBeenLastCalledWith('c1', 'Old, typed here too', 0);
    expect(current.save).not.toHaveBeenCalledWith('n1', expect.anything(), expect.anything());
  });

  it('sends the last letters when switching notes and when closed', () => {
    vi.useFakeTimers();
    current = fakeNotes([note('n1', 'One'), note('n2', 'Two')]);
    const { unmount } = render(<NotesTool />);
    fireEvent.change(box(), { target: { value: 'One!' } });
    fireEvent.click(screen.getByRole('button', { name: 'Two' }));
    expect(current.save).toHaveBeenLastCalledWith('n1', 'One!', 0);
    fireEvent.change(box(), { target: { value: 'Two!' } });
    unmount();
    expect(current.save).toHaveBeenLastCalledWith('n2', 'Two!', 0);
  });
});
