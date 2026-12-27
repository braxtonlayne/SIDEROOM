import { Button, Modal } from '@sideroom/ui';
import { useEffect, useState, type FormEvent } from 'react';
import { apiFetch } from '../../api/client';
import { useT } from '../../i18n';
import { toForumTag, type ForumTag } from '../forum/forumLogic';
import { useThreads, type ThreadInfo } from './threadStore';
import '../forum/forum.css';

/** Most tags one post can carry (`MAX_APPLIED_TAGS`). */
const MAX_APPLIED = 5;

/** Change the tags of a forum or media post (D-1093). Moderated tags are for moderators. */
export function ThreadTagsDialog({
  thread,
  canModerate,
  onClose,
}: {
  thread: ThreadInfo;
  canModerate: boolean;
  onClose: () => void;
}) {
  const t = useT();
  const [forum, setForum] = useState<{ tags: ForumTag[]; requireTag: boolean } | null>(null);
  const [picked, setPicked] = useState<string[]>(thread.appliedTags);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let live = true;
    apiFetch<{ available_tags?: unknown[] | null; flags?: number | null }>(
      `/channels/${thread.parentId}`,
      { retries: 0 },
    )
      .then((c) => {
        if (!live) return;
        setForum({
          tags: (c.available_tags ?? []).map(toForumTag).filter((x): x is ForumTag => x !== null),
          requireTag: ((c.flags ?? 0) & 16) !== 0,
        });
      })
      .catch(() => live && setError(t('lounge.threadTags.error')));
    return () => {
      live = false;
    };
  }, [thread.parentId, t]);

  const toggle = (id: string) =>
    setPicked((cur) =>
      cur.includes(id)
        ? cur.filter((x) => x !== id)
        : cur.length >= MAX_APPLIED
          ? cur
          : [...cur, id],
    );

  const save = async (e: FormEvent) => {
    e.preventDefault();
    if (!forum) return;
    // A tag the forum no longer has cannot be sent back.
    const applied = picked.filter((id) => forum.tags.some((tag) => tag.id === id));
    if (forum.requireTag && !canModerate && applied.length === 0) {
      setError(t('lounge.newPost.tagRequired'));
      return;
    }
    setBusy(true);
    setError(null);
    try {
      await useThreads.getState().update(thread.id, { applied_tags: applied });
      onClose();
    } catch {
      setError(t('lounge.threadTags.error'));
      setBusy(false);
    }
  };

  return (
    <Modal open onClose={onClose} size="sm" title={t('lounge.threadTags.title')}>
      <form className="lng-form" onSubmit={(e) => void save(e)}>
        {forum && forum.tags.length === 0 && (
          <p className="lng-muted">{t('lounge.threadTags.none')}</p>
        )}
        {forum && forum.tags.length > 0 && (
          <div role="group" aria-label={t('lounge.newPost.tags')} className="lng-forum-chips">
            {forum.tags.map((tag) => (
              <button
                key={tag.id}
                type="button"
                className="lng-tag lng-tag-filter"
                aria-pressed={picked.includes(tag.id)}
                disabled={tag.moderated && !canModerate}
                onClick={() => toggle(tag.id)}
              >
                {tag.emoji ?? ''} {tag.name}
              </button>
            ))}
          </div>
        )}
        {error && (
          <p className="lng-muted" role="alert">
            {error}
          </p>
        )}
        <div className="lng-form-actions">
          <Button variant="ghost" onClick={onClose}>
            {t('lounge.createThread.cancel')}
          </Button>
          <Button type="submit" loading={busy} disabled={!forum || forum.tags.length === 0}>
            {t('lounge.threadSettings.save')}
          </Button>
        </div>
      </form>
    </Modal>
  );
}
