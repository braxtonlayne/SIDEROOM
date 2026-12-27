/**
 * UTL-DEV-001: the notes store, written to be embedded. The scratchpad tool, a pinned sticky note and (later) a
 * music player skin all read the same store: `useNotes()` for React, or `store.getState()` / `subscribe` without it.
 *
 * Plaintext exists only here, in memory. Every write is encrypted first (`./crypto`), and what reaches the server
 * is the ciphertext and a revision. A save that finds the note changed elsewhere (409) never loses an edit: the
 * other browser's version is kept as the note and the local text becomes a "conflict copy". Text that was queued
 * or waiting against the replaced version goes into that copy too, never over the other browser's version.
 */
import { NOTES_PURGE_EVENT } from '../../pwa/notesKeys';
import { ApiError, apiFetch } from '../../api/client';
import {
  type KeyStorage,
  NotesCryptoError,
  type RecoveryBundle,
  createNotesKey,
  decryptNote,
  encryptNote,
  fromBase64,
  indexedDbKeys,
  openRecoveryBundle,
  toBase64,
} from './crypto';

export interface RemoteNote {
  note_id: string;
  ciphertext: string;
  revision: number;
  updated_at: string;
}

export interface NotesApi {
  list(): Promise<RemoteNote[]>;
  put(id: string, ciphertext: string, baseRevision: number | null): Promise<RemoteNote>;
  remove(id: string): Promise<void>;
}

export const notesApi: NotesApi = {
  list: () => apiFetch<RemoteNote[]>('/users/@me/tools/notes'),
  put: (id, ciphertext, baseRevision) =>
    apiFetch<RemoteNote>(`/users/@me/tools/notes/${id}`, {
      method: 'PUT',
      json: baseRevision === null ? { ciphertext } : { ciphertext, base_revision: baseRevision },
      retries: 0,
    }),
  remove: (id) => apiFetch<void>(`/users/@me/tools/notes/${id}`, { method: 'DELETE', retries: 0 }),
};

export interface Note {
  id: string;
  text: string;
  revision: number;
  updatedAt: string;
  /** This note could not be opened with the key (damaged, or made with another key). Its text is empty. */
  unreadable: boolean;
  /** How many times another browser's version has replaced this note here. Pass it back to `save`. */
  replaced?: number;
  /** The copy that holds this browser's text from the last replacement. */
  movedTo?: string;
}

export type NotesStatus = 'loading' | 'no-key' | 'ready' | 'error';

export interface NotesState {
  status: NotesStatus;
  notes: Note[];
  /** Notes on the server that this browser cannot open yet (shown when there is no key). */
  remoteCount: number;
  /** The recovery bundle for this browser's key, for "download recovery file". */
  bundle: RecoveryBundle | null;
  /** The last problem, as a code the UI turns into words. */
  problem: 'offline' | 'full' | 'tooBig' | 'badPassphrase' | 'badFile' | 'unsupported' | null;
}

/** The longest plaintext that surely fits the 64 KiB ciphertext cap (UTF-8, plus 29 bytes of overhead). */
export const MAX_NOTE_TEXT_BYTES = 64 * 1024 - 64;

export interface NotesStore {
  getState(): NotesState;
  subscribe(listener: () => void): () => void;
  init(): Promise<void>;
  /** First use: make the key, wrap it with `passphrase`. Resolves with the recovery bundle to offer as a file. */
  setup(passphrase: string, rounds?: number): Promise<RecoveryBundle | null>;
  /** New browser: open a recovery file and load the notes. */
  restore(bundleJson: string, passphrase: string): Promise<boolean>;
  create(text?: string): Promise<string | null>;
  /**
   * Resolves `true` only when the text reached the server (or was kept as a copy after a conflict).
   * `version` is the note's `replaced` count when this text was started. An editor that holds text for a while
   * must pass it, so that text written against a replaced version goes to the copy.
   */
  save(id: string, text: string, version?: number): Promise<boolean>;
  remove(id: string): Promise<void>;
  /** Give up on notes that cannot be opened: delete them all on the server and start again with a new key. */
  startOver(): Promise<void>;
  /** The recovery file the member keeps: the notes key wrapped with their passphrase. Never contains plaintext. */
  exportFile(): string | null;
  /**
   * A surface that holds text before saving it registers here. `send` hands that text to `save` at once and
   * returns the save, or returns `null` when it holds nothing. Returns the unregister function.
   */
  hold(send: () => Promise<unknown> | null): () => void;
  /**
   * Send everything still unsent, then forget the key. Resolves `false`, still unlocked, when some text could
   * not be saved: locking would lose it.
   */
  lockIfSaved(): Promise<boolean>;
  /** Forget the key in this browser, unsent text or not (sign-out). The notes stay on the server. */
  lock(): Promise<void>;
}

export interface NotesDeps {
  keys: KeyStorage;
  api?: NotesApi;
  uuid?: () => string;
}

const EMPTY: NotesState = {
  status: 'loading',
  notes: [],
  remoteCount: 0,
  bundle: null,
  problem: null,
};

const newest = (a: Note, b: Note) =>
  b.updatedAt.localeCompare(a.updatedAt) || a.id.localeCompare(b.id);

export function createNotesStore(deps: NotesDeps): NotesStore {
  const api = deps.api ?? notesApi;
  const uuid = deps.uuid ?? (() => crypto.randomUUID());
  let state: NotesState = EMPTY;
  let key: CryptoKey | null = null;
  const listeners = new Set<() => void>();
  // Saves of one note run one after another, so each starts from the revision the last one returned.
  const chains = new Map<string, Promise<unknown>>();
  // Both keyed by note and version. `latest` is the newest text asked to be saved; `copies` is the conflict copy
  // of a replaced version and the text last put into it.
  const latest = new Map<string, string>();
  const copies = new Map<string, { id: string; text: string }>();
  // Text handed to `save` that the server does not have yet, by the same key as `latest`.
  const unsent = new Map<string, { id: string; version: number; text: string; failed: boolean }>();
  const holders = new Set<() => Promise<unknown> | null>();
  const removed = new Set<string>();

  const forgetUnsent = (id: string) => {
    removed.add(id);
    for (const [edit, e] of unsent) if (e.id === id) unsent.delete(edit);
  };

  const set = (patch: Partial<NotesState>) => {
    state = { ...state, ...patch };
    for (const l of [...listeners]) l();
  };
  const upsert = (n: Note) =>
    set({ notes: [...state.notes.filter((x) => x.id !== n.id), n].sort(newest) });

  const open = async (r: RemoteNote): Promise<Note> => {
    try {
      const text = await decryptNote(key!, fromBase64(r.ciphertext), r.note_id);
      return {
        id: r.note_id,
        text,
        revision: r.revision,
        updatedAt: r.updated_at,
        unreadable: false,
      };
    } catch {
      return {
        id: r.note_id,
        text: '',
        revision: r.revision,
        updatedAt: r.updated_at,
        unreadable: true,
      };
    }
  };

  const fail = (e: unknown): NotesState['problem'] => {
    if (e instanceof NotesCryptoError) {
      return e.problem === 'bad-passphrase'
        ? 'badPassphrase'
        : e.problem === 'unsupported'
          ? 'unsupported'
          : 'badFile';
    }
    if (e instanceof ApiError && e.status === 409) return 'full';
    if (e instanceof ApiError && e.status === 400) return 'tooBig';
    return 'offline';
  };

  const versionOf = (id: string) => state.notes.find((n) => n.id === id)?.replaced ?? 0;

  /**
   * Keep the text of the replaced version `edit` in its conflict copy, creating the copy the first time.
   * `placed` runs once the copy (if one is needed) is in the list, before it has reached the server.
   */
  const keepAsCopy = async (edit: string, placed?: (copyId?: string) => void): Promise<boolean> => {
    const text = latest.get(edit) ?? '';
    const had = copies.get(edit);
    const here = had ? state.notes.find((n) => n.id === had.id) : undefined;
    if (had && here) {
      placed?.(had.id);
      if (had.text !== text) {
        had.text = text;
        return store.save(had.id, text);
      }
      // Already there. If the copy never reached the server, send what it holds now (which may be newer).
      return here.revision > 0 ? true : store.save(had.id, here.text);
    }
    if (text.trim() === '') {
      placed?.();
      return true;
    }
    const id = uuid();
    copies.set(edit, { id, text });
    upsert({ id, text, revision: 0, updatedAt: new Date().toISOString(), unreadable: false });
    placed?.(id);
    return store.save(id, text);
  };

  const loadAll = async () => {
    const remote = await api.list();
    const notes = await Promise.all(remote.map(open));
    set({ status: 'ready', notes: notes.sort(newest), remoteCount: remote.length, problem: null });
  };

  const store: NotesStore = {
    getState: () => state,
    subscribe(l) {
      listeners.add(l);
      return () => listeners.delete(l);
    },

    async init() {
      set({ status: 'loading', problem: null });
      try {
        const held = await deps.keys.load();
        if (!held) {
          const remote = await api.list().catch(() => []);
          set({ status: 'no-key', remoteCount: remote.length, notes: [], bundle: null });
          return;
        }
        key = held.key;
        set({ bundle: held.bundle });
        await loadAll();
      } catch (e) {
        set({ status: 'error', problem: fail(e) });
      }
    },

    async setup(passphrase, rounds) {
      try {
        const made = await createNotesKey(passphrase, rounds);
        await deps.keys.save(made.key, made.bundle);
        key = made.key;
        set({ status: 'ready', bundle: made.bundle, notes: [], problem: null });
        return made.bundle;
      } catch (e) {
        set({ problem: fail(e) });
        return null;
      }
    },

    async restore(bundleJson, passphrase) {
      try {
        let parsed: unknown;
        try {
          parsed = JSON.parse(bundleJson);
        } catch {
          throw new NotesCryptoError('bad-bundle');
        }
        // A whole export file holds the bundle under `key`; a bare recovery file is the bundle itself.
        const raw = parsed as { key?: unknown; kind?: unknown } | null;
        const bundle = (raw && raw.kind === 'sideroom-notes' ? raw.key : parsed) as RecoveryBundle;
        const opened = await openRecoveryBundle(bundle, passphrase);
        await deps.keys.save(opened, bundle);
        key = opened;
        set({ bundle, problem: null });
        await loadAll();
        return true;
      } catch (e) {
        set({ problem: fail(e) });
        return false;
      }
    },

    async create(text = '') {
      if (!key) return null;
      const id = uuid();
      const note: Note = {
        id,
        text,
        revision: 0,
        updatedAt: new Date().toISOString(),
        unreadable: false,
      };
      upsert(note);
      await store.save(id, text);
      return id;
    },

    save(id, text, version) {
      // Read now, not when the queue reaches this save: a save queued before a conflict is stale after it.
      const seen = version ?? versionOf(id);
      const edit = `${id} ${seen}`;
      latest.set(edit, text);
      // Nothing to lose in a locked store, a deleted note, or a new note with nothing in it.
      const empty = text === '' && state.notes.find((n) => n.id === id)?.revision === 0;
      if (key && !removed.has(id) && !empty) {
        unsent.set(edit, { id, version: seen, text, failed: false });
      } else unsent.delete(edit);
      const run = async (): Promise<boolean> => {
        if (!key) return false;
        if (new TextEncoder().encode(text).length > MAX_NOTE_TEXT_BYTES) {
          set({ problem: 'tooBig' });
          return false;
        }
        const cur = state.notes.find((n) => n.id === id);
        if (!cur) return false;
        if (seen !== versionOf(id)) return keepAsCopy(edit);
        const wire = toBase64(await encryptNote(key, text, id));
        try {
          const saved = await api.put(id, wire, cur.revision === 0 ? null : cur.revision);
          upsert({
            ...cur,
            text,
            revision: saved.revision,
            updatedAt: saved.updated_at,
            unreadable: false,
          });
          set({ problem: null });
          return true;
        } catch (e) {
          if (e instanceof ApiError && e.status === 409 && cur.revision !== 0) {
            // Changed elsewhere: take the other version as the note and keep ours as a copy.
            try {
              const remote = (await api.list()).find((r) => r.note_id === id);
              if (remote) {
                const theirs = await open(remote);
                // The copy goes in first, so whoever sees the note replaced also sees where our text went.
                const kept = await keepAsCopy(edit, (copyId) =>
                  upsert({ ...theirs, replaced: seen + 1, movedTo: copyId }),
                );
                // A copy that did not reach the server keeps its own problem on show.
                if (kept) set({ problem: null });
                return kept;
              }
            } catch (listError) {
              set({ problem: fail(listError) });
              return false;
            }
          }
          set({ problem: fail(e) });
          return false;
        }
      };
      const prev = chains.get(id) ?? Promise.resolve();
      const next = prev.then(run, run).then((ok) => {
        const entry = unsent.get(edit);
        if (entry?.text === text) {
          if (ok) unsent.delete(edit);
          else entry.failed = true;
        }
        return ok;
      });
      chains.set(id, next);
      return next;
    },

    async remove(id) {
      const had = state.notes.find((n) => n.id === id);
      set({ notes: state.notes.filter((n) => n.id !== id) });
      if (!had || had.revision === 0) return forgetUnsent(id);
      try {
        await api.remove(id);
        forgetUnsent(id);
      } catch (e) {
        if (e instanceof ApiError && e.status === 404) return forgetUnsent(id);
        upsert(had);
        set({ problem: fail(e) });
      }
    },

    async startOver() {
      try {
        const remote = await api.list();
        await Promise.all(remote.map((r) => api.remove(r.note_id)));
        await deps.keys.clear();
        key = null;
        latest.clear();
        copies.clear();
        set({ status: 'no-key', notes: [], remoteCount: 0, bundle: null, problem: null });
      } catch (e) {
        set({ problem: fail(e) });
      }
    },

    exportFile() {
      if (!state.bundle) return null;
      // The key wrapped with the passphrase, nothing else: the notes themselves are on the server as ciphertext.
      return JSON.stringify({ kind: 'sideroom-notes', v: 1, key: state.bundle });
    },

    hold(send) {
      holders.add(send);
      return () => holders.delete(send);
    },

    async lockIfSaved() {
      // Text typed while a pass is in flight is picked up by the next; someone who never stops gets `false`.
      for (let pass = 0; pass < 5; pass++) {
        const sends = [...holders].map((send) => send()).filter((p) => p !== null);
        for (const e of [...unsent.values()]) sends.push(store.save(e.id, e.text, e.version));
        if (sends.length === 0) {
          await store.lock();
          return true;
        }
        await Promise.all(sends);
        if ([...unsent.values()].some((e) => e.failed)) return false;
      }
      return false;
    },

    async lock() {
      await deps.keys.clear();
      key = null;
      latest.clear();
      copies.clear();
      unsent.clear();
      set({ status: 'no-key', notes: [], bundle: null });
    },
  };
  return store;
}

const shared = new Map<string, NotesStore>();

// Sign-out (`pwa/signOutPurge`) asks every open store to forget its key; this module is loaded only once Notes is used.
if (typeof window !== 'undefined')
  window.addEventListener(NOTES_PURGE_EVENT, () => {
    for (const s of shared.values()) void s.lock().catch(() => undefined);
  });

/** The page-wide store of an account (one per signed-in user id). */
export function notesStoreFor(userId: string): NotesStore {
  let s = shared.get(userId);
  if (!s) {
    s = createNotesStore({ keys: indexedDbKeys(userId) });
    shared.set(userId, s);
  }
  return s;
}

/** Tests: forget the shared stores. */
export function resetSharedNotes(): void {
  shared.clear();
}
