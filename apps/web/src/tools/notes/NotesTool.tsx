import { useCallback, useEffect, useRef, useState } from 'react';
import { useT } from '../../i18n';
import { Field, Problem, Root } from '../dev/parts';
import type { Note, NotesState, NotesStore } from './notesStore';
import { useNotes } from './useNotes';

export const MIN_PASSPHRASE = 10;
const SAVE_DELAY_MS = 800;

function download(name: string, text: string, type = 'application/json') {
  const url = URL.createObjectURL(new Blob([text], { type }));
  const a = document.createElement('a');
  a.href = url;
  a.download = name;
  a.click();
  setTimeout(() => URL.revokeObjectURL(url), 1000);
}

/** Text the server does not have yet, and the version of the note it was written against. */
interface Unsent {
  text: string;
  version: number;
  failed: boolean;
}

const titleOf = (n: Note) => n.text.split('\n', 1)[0]?.trim().slice(0, 60) || '';

/** The encrypted scratchpad: notes are encrypted in this browser; the server holds ciphertext it cannot read. */
export default function NotesTool() {
  const t = useT();
  const { state, store } = useNotes();

  return (
    <Root label={t('tools.notes.name')}>
      <p className="ud-muted">{t('tools.notes.privacy')}</p>
      {state.problem ? <Problem>{t(`tools.notes.problem.${state.problem}`)}</Problem> : null}
      {!store || state.status === 'loading' ? (
        <p role="status" className="ud-muted">
          {t('tools.notes.loading')}
        </p>
      ) : state.status === 'error' ? (
        <button type="button" className="ud-btn" onClick={() => void store.init()}>
          {t('tools.notes.retry')}
        </button>
      ) : state.status === 'no-key' ? (
        <Setup state={state} store={store} />
      ) : (
        <Editor state={state} store={store} />
      )}
    </Root>
  );
}

function Setup({ state, store }: { state: NotesState; store: NotesStore }) {
  const t = useT();
  const [pass, setPass] = useState('');
  const [again, setAgain] = useState('');
  const [busy, setBusy] = useState(false);
  const [restorePass, setRestorePass] = useState('');
  const [confirmReset, setConfirmReset] = useState(false);
  const file = useRef<HTMLInputElement>(null);
  const hasRemote = state.remoteCount > 0;
  const weak = pass.length > 0 && pass.length < MIN_PASSPHRASE;
  const mismatch = again.length > 0 && again !== pass;

  return (
    <>
      {hasRemote ? (
        <p className="ud-warn" role="note">
          {t('tools.notes.otherBrowser', { n: state.remoteCount })}
        </p>
      ) : null}

      <section aria-labelledby="ud-notes-restore">
        <h4 id="ud-notes-restore">{t('tools.notes.restoreTitle')}</h4>
        <div className="ud-row">
          <Field label={t('tools.notes.recoveryFile')}>
            <input ref={file} type="file" accept=".json,application/json" />
          </Field>
          <Field label={t('tools.notes.passphrase')}>
            <input
              type="password"
              autoComplete="off"
              value={restorePass}
              onChange={(e) => setRestorePass(e.target.value)}
            />
          </Field>
          <button
            type="button"
            className="ud-btn"
            disabled={busy || restorePass === ''}
            onClick={() => {
              const f = file.current?.files?.[0];
              if (!f) return;
              setBusy(true);
              void f
                .text()
                .then((text) => store.restore(text, restorePass))
                .finally(() => setBusy(false));
            }}
          >
            {t('tools.notes.restore')}
          </button>
        </div>
      </section>

      <section aria-labelledby="ud-notes-new">
        <h4 id="ud-notes-new">
          {hasRemote ? t('tools.notes.startOverTitle') : t('tools.notes.setupTitle')}
        </h4>
        {hasRemote ? (
          <>
            <p className="ud-muted">{t('tools.notes.startOverBody')}</p>
            {confirmReset ? (
              <div className="ud-row">
                <button type="button" className="ud-btn" onClick={() => void store.startOver()}>
                  {t('tools.notes.startOverConfirm')}
                </button>
                <button type="button" className="ud-btn" onClick={() => setConfirmReset(false)}>
                  {t('tools.notes.cancel')}
                </button>
              </div>
            ) : (
              <button type="button" className="ud-btn" onClick={() => setConfirmReset(true)}>
                {t('tools.notes.startOver')}
              </button>
            )}
          </>
        ) : (
          <>
            <p className="ud-warn" role="note">
              {t('tools.notes.lostKey')}
            </p>
            <div className="ud-row">
              <Field label={t('tools.notes.passphrase')}>
                <input
                  type="password"
                  autoComplete="new-password"
                  value={pass}
                  aria-invalid={weak}
                  onChange={(e) => setPass(e.target.value)}
                />
              </Field>
              <Field label={t('tools.notes.passphraseAgain')}>
                <input
                  type="password"
                  autoComplete="new-password"
                  value={again}
                  aria-invalid={mismatch}
                  onChange={(e) => setAgain(e.target.value)}
                />
              </Field>
            </div>
            {weak ? (
              <Problem>{t('tools.notes.passphraseShort', { n: MIN_PASSPHRASE })}</Problem>
            ) : null}
            {mismatch ? <Problem>{t('tools.notes.passphraseMismatch')}</Problem> : null}
            <button
              type="button"
              className="ud-btn ud-btn-primary"
              disabled={busy || pass.length < MIN_PASSPHRASE || pass !== again}
              onClick={() => {
                setBusy(true);
                void store
                  .setup(pass)
                  .then((bundle) => {
                    // Offer the recovery file at once: it is the only way into these notes from another browser.
                    if (bundle) download('sideroom-notes-recovery.json', store.exportFile() ?? '');
                  })
                  .finally(() => setBusy(false));
              }}
            >
              {busy ? t('tools.notes.creating') : t('tools.notes.create')}
            </button>
          </>
        )}
      </section>
    </>
  );
}

function Editor({ state, store }: { state: NotesState; store: NotesStore }) {
  const t = useT();
  const [selected, setSelected] = useState<string | null>(null);
  const [draft, setDraft] = useState('');
  /** Per note, so switching notes or closing the tool drops nothing. */
  const unsent = useRef(new Map<string, Unsent>());
  const [, setTick] = useState(0);
  const repaint = useCallback(() => setTick((n) => n + 1), []);
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const draftFor = useRef<string | null>(null);
  const draftVersion = useRef(0);
  /** The conflict copy the editor was last moved to, to say why. */
  const [movedTo, setMovedTo] = useState<string | null>(null);
  const [lockConfirm, setLockConfirm] = useState(false);
  /** Locking was refused because some text is not saved; the member may still lock and lose it. */
  const [lockRefused, setLockRefused] = useState(false);

  const current = state.notes.find((n) => n.id === selected) ?? null;
  const held = current ? unsent.current.get(current.id) : undefined;

  const stopTimer = useCallback(() => {
    if (timer.current) clearTimeout(timer.current);
    timer.current = null;
  }, []);

  const flush = useCallback(
    async (id: string) => {
      stopTimer();
      const entry = unsent.current.get(id);
      if (!entry) return true;
      const ok = await store.save(id, entry.text, entry.version);
      // Newer text typed meanwhile is a new entry with its own save.
      if (unsent.current.get(id) !== entry) return ok;
      if (ok) unsent.current.delete(id);
      else entry.failed = true;
      repaint();
      return ok;
    },
    [store, stopTimer, repaint],
  );

  // Pick the newest note when nothing is selected or the selected one is gone.
  useEffect(() => {
    if (current === null && state.notes[0]) {
      setSelected(state.notes[0].id);
    }
  }, [current, state.notes]);

  // Load the text when the selection changes, or when another device's version replaced the note (not on every
  // save of the same note).
  useEffect(() => {
    if (!current) return;
    const version = current.replaced ?? 0;
    const waiting = unsent.current.get(current.id);
    if (draftFor.current !== current.id) {
      draftFor.current = current.id;
      draftVersion.current = waiting ? waiting.version : version;
      setDraft(waiting ? waiting.text : current.text);
    }
    if (draftVersion.current === version) return;
    stopTimer();
    unsent.current.delete(current.id);
    draftVersion.current = version;
    const copy = current.movedTo;
    if (waiting && copy && store.getState().notes.some((n) => n.id === copy)) {
      // Keep typing in the copy; the other device's version stays in the original.
      unsent.current.set(copy, { text: waiting.text, version: 0, failed: false });
      draftFor.current = copy;
      draftVersion.current = 0;
      setDraft(waiting.text);
      setSelected(copy);
      setMovedTo(copy);
      void flush(copy);
      return;
    }
    // No copy to move to: the store makes one for this text.
    if (waiting) void store.save(current.id, waiting.text, waiting.version);
    setDraft(current.text);
  }, [current, store, flush, stopTimer]);

  // Locking asks for the text still waiting here.
  useEffect(
    () =>
      store.hold(() => {
        const ids = [...unsent.current.keys()];
        return ids.length ? Promise.all(ids.map(flush)) : null;
      }),
    [store, flush],
  );

  // Send what is still waiting when the editor goes away.
  useEffect(() => {
    const waiting = unsent.current;
    return () => {
      stopTimer();
      for (const [id, entry] of waiting) void store.save(id, entry.text, entry.version);
    };
  }, [store, stopTimer]);

  const change = (text: string) => {
    setDraft(text);
    if (!current) return;
    const id = current.id;
    unsent.current.set(id, { text, version: draftVersion.current, failed: false });
    repaint();
    stopTimer();
    timer.current = setTimeout(() => void flush(id), SAVE_DELAY_MS);
  };

  const select = (id: string) => {
    if (current) void flush(current.id);
    draftFor.current = null;
    setSelected(id);
  };

  return (
    <>
      <div className="ud-row">
        <button
          type="button"
          className="ud-btn ud-btn-primary"
          onClick={() => {
            if (current) void flush(current.id);
            void store.create('').then((id) => {
              draftFor.current = null;
              if (id) setSelected(id);
            });
          }}
        >
          {t('tools.notes.newNote')}
        </button>
        <span className="ud-muted" role="status" aria-live="polite">
          {held?.failed
            ? t('tools.notes.notSaved')
            : held
              ? t('tools.notes.saving')
              : t('tools.notes.saved')}
        </span>
      </div>
      {movedTo !== null && movedTo === selected ? (
        <p className="ud-warn" role="alert">{t('p116n.notes.conflict')}</p>
      ) : null}
      <div className="ud-notes-layout">
        <ul className="ud-notes-list" aria-label={t('tools.notes.list')}>
          {state.notes.length === 0 ? <li className="ud-muted">{t('tools.notes.empty')}</li> : null}
          {state.notes.map((n) => (
            <li key={n.id}>
              <button
                type="button"
                className="ud-btn ud-notes-item"
                aria-current={n.id === selected}
                onClick={() => select(n.id)}
              >
                {n.unreadable
                  ? t('tools.notes.unreadable')
                  : (n.id === selected ? titleOf({ ...n, text: draft }) : titleOf(n)) ||
                    t('tools.notes.untitled')}
              </button>
            </li>
          ))}
        </ul>
        <div>
          {current ? (
            current.unreadable ? (
              <p className="ud-muted">{t('tools.notes.unreadableBody')}</p>
            ) : (
              <Field label={t('tools.notes.text')}>
                <textarea
                  value={draft}
                  spellCheck
                  onChange={(e) => change(e.target.value)}
                  onBlur={() => void flush(current.id)}
                />
              </Field>
            )
          ) : null}
          {current ? (
            <div className="ud-row">
              <button
                type="button"
                className="ud-btn"
                onClick={() => {
                  stopTimer();
                  unsent.current.delete(current.id);
                  void store.remove(current.id);
                }}
              >
                {t('tools.notes.delete')}
              </button>
            </div>
          ) : null}
        </div>
      </div>
      <div className="ud-row">
        <button
          type="button"
          className="ud-btn"
          onClick={() => download('sideroom-notes-recovery.json', store.exportFile() ?? '')}
        >
          {t('tools.notes.downloadRecovery')}
        </button>
        <button
          type="button"
          className="ud-btn"
          disabled={state.notes.length === 0}
          onClick={() =>
            download(
              'sideroom-notes.txt',
              state.notes
                .filter((n) => !n.unreadable)
                .map((n) => n.text)
                .join('\n\n----\n\n'),
              'text/plain',
            )
          }
        >
          {t('tools.notes.downloadText')}
        </button>
        {lockConfirm ? (
          <>
            <button
              type="button"
              className="ud-btn"
              onClick={() =>
                // Sends what is waiting first, and stays unlocked when some of it cannot be saved.
                void store.lockIfSaved().then((locked) => setLockRefused(!locked))
              }
            >
              {t('tools.notes.lockConfirm')}
            </button>
            {lockRefused ? (
              <button type="button" className="ud-btn" onClick={() => void store.lock()}>
                {t('p116n.notes.lockAnyway')}
              </button>
            ) : null}
            <button
              type="button"
              className="ud-btn"
              onClick={() => {
                setLockConfirm(false);
                setLockRefused(false);
              }}
            >
              {t('tools.notes.cancel')}
            </button>
          </>
        ) : (
          <button type="button" className="ud-btn" onClick={() => setLockConfirm(true)}>
            {t('tools.notes.lock')}
          </button>
        )}
      </div>
      {lockConfirm ? <p className="ud-warn">{t('tools.notes.lockBody')}</p> : null}
      {lockRefused ? (
        <p className="ud-warn" role="alert">
          {t('p116n.notes.unsaved')}
        </p>
      ) : null}
      <p className="ud-muted">{t('tools.notes.lostKey')}</p>
    </>
  );
}
