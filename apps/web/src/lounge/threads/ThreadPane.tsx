import { Button, DropdownMenu, Icon, type MenuEntry } from '@sideroom/ui';
import { useEffect, useRef, useState, type DragEvent } from 'react';
import { apiFetch } from '../../api/client';
import { useT } from '../../i18n';
import { Composer, type ComposerHandle } from '../Composer';
import { useChannels, useCurrentUser, useGuild, useMessages, type Message } from '../data';
import { isMuted, MUTE_DURATIONS, useNotifSettings } from '../shell/notifSettings';
import { ThreadMembers } from './ThreadMembers';
import { ThreadSettingsDialog } from './ThreadSettingsDialog';
import { ThreadTagsDialog } from './ThreadTagsDialog';
import { threadCaps } from './threadCaps';
import { MessageList } from '../MessageList';
import { useLoungeGoto, useLoungeGotoThread } from '../nav';
import { useMyTimeout } from '../timeout';
import { useThreads } from './threadStore';
import { failWith, reportActionError } from '../actionError';
import './threads.css';

/** A thread opened beside its parent channel: header, messages and composer (LNG-THR-001 UI). */
export function ThreadPane({
  guildId,
  parentId,
  threadId,
  fullView = false,
}: {
  guildId: string;
  parentId: string;
  threadId: string;
  /** The URL is `/channels/:guild/:thread`, the full-view address (G-31). */
  fullView?: boolean;
}) {
  const t = useT();
  const thread = useThreads((s) => s.byId[threadId]);
  const guild = useGuild(guildId);
  const timedOutUntil = useMyTimeout(guildId);
  const goto = useLoungeGoto();
  const gotoThread = useLoungeGotoThread();
  const [replyTo, setReplyTo] = useState<Message | null>(null);
  const [editing, setEditing] = useState<Message | null>(null);
  const [missing, setMissing] = useState(false);
  const [busy, setBusy] = useState(false);
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [tagsOpen, setTagsOpen] = useState(false);
  const [dragging, setDragging] = useState(false);
  const composer = useRef<ComposerHandle | null>(null);
  const { messages } = useMessages(threadId);
  const parent = useChannels(guildId).find((c) => c.id === parentId);
  const me = useCurrentUser();
  const notif = useNotifSettings((s) => s.byGuild[guildId]);
  const muted = isMuted(notif?.channels[threadId]);
  const patchChannel = useNotifSettings((s) => s.patchChannel);

  // A link to a thread the store has not seen (archived, or opened from a bookmark): fetch it once.
  useEffect(() => {
    if (thread) return;
    let live = true;
    apiFetch<Parameters<ReturnType<typeof useThreads.getState>['upsert']>[0][number]>(
      `/channels/${threadId}`,
      { retries: 0 },
    )
      .then((w) => live && useThreads.getState().upsert([w]))
      .catch(() => live && setMissing(true));
    return () => {
      live = false;
    };
  }, [thread, threadId]);

  useEffect(() => {
    void useNotifSettings.getState().load(guildId);
  }, [guildId]);

  const close = () => goto(guildId, parentId);
  const toggleFollow = async () => {
    if (!thread || busy) return;
    setBusy(true);
    try {
      if (thread.joined) await useThreads.getState().leave(threadId);
      else await useThreads.getState().join(threadId);
    } catch {
      // The button keeps its true state; say why nothing changed (SEC-AUD-036).
      reportActionError(
        thread.joined ? 'lounge.actionError.leaveThread' : 'lounge.actionError.followThread',
      );
    } finally {
      setBusy(false);
    }
  };

  const perms = parent?.permissions;
  const manageThreads = perms?.manageThreads ?? guild?.permissions.manageThreads ?? false;
  const forumPost = parent?.type === 'forum' || parent?.type === 'media';
  const caps = thread
    ? threadCaps({
        thread,
        viewerId: me.id,
        manageThreads,
        sendInThreads: !timedOutUntil && (perms?.sendInThreads ?? true),
        forumPost,
      })
    : null;
  const change = (patch: Parameters<ReturnType<typeof useThreads.getState>['update']>[1]) =>
    void useThreads.getState().update(threadId, patch).catch(failWith('lounge.actionError.thread'));
  const manageEntries: MenuEntry[] = [];
  if (caps?.edit)
    manageEntries.push({
      label: forumPost ? t('lounge.threadPane.closePost') : t('lounge.threadPane.closeThread'),
      onSelect: () => change({ archived: true }),
    });
  if (caps?.reopen)
    manageEntries.push({
      label: forumPost ? t('lounge.threadPane.reopenPost') : t('lounge.threadPane.reopenThread'),
      onSelect: () => change({ archived: false }),
    });
  if (caps?.tags)
    manageEntries.push({
      label: t('lounge.threadPane.editTags'),
      onSelect: () => setTagsOpen(true),
    });
  if (caps?.pin && thread)
    manageEntries.push({
      label: thread.pinned ? t('lounge.threadPane.unpinPost') : t('lounge.threadPane.pinPost'),
      onSelect: () => change({ flags: thread.pinned ? 0 : 2 }),
    });
  if (caps?.edit || caps?.remove)
    manageEntries.push({
      label: t('lounge.threadPane.settings'),
      onSelect: () => setSettingsOpen(true),
    });
  const quiet = (p: Promise<void>) => void p.catch(failWith('lounge.actionError.notify'));
  const menu: MenuEntry[] = [
    ...(thread
      ? [
          {
            label: thread.joined
              ? t('lounge.threadPane.leaveThread')
              : t('lounge.threadPane.joinThread'),
            onSelect: () => void toggleFollow(),
          } satisfies MenuEntry,
        ]
      : []),
    muted
      ? {
          label: t('lounge.threadPane.unmute'),
          onSelect: () => quiet(patchChannel(guildId, threadId, { mute: { muted: false } })),
        }
      : {
          type: 'submenu',
          label: t('lounge.threadPane.mute'),
          items: MUTE_DURATIONS.map((d) => ({
            label: d.label,
            onSelect: () =>
              quiet(patchChannel(guildId, threadId, { mute: { muted: true, seconds: d.seconds } })),
          })),
        },
    {
      // Full view has its own address (`/channels/:guild/:thread`), so the back button and links work (G-31).
      label: fullView ? t('lounge.threadPane.sidePane') : t('lounge.threadPane.fullView'),
      onSelect: () =>
        fullView ? gotoThread(guildId, parentId, threadId) : goto(guildId, threadId),
    },
    ...(manageEntries.length > 0
      ? [{ type: 'separator' } satisfies MenuEntry, ...manageEntries]
      : []),
  ];
  const name = thread?.name ?? t('lounge.threadPane.defaultName');
  const canSend = !thread?.locked;

  const editLast = () => {
    for (let i = messages.length - 1; i >= 0; i--) {
      const m = messages[i];
      if (m && m.author.id === me.id && !m.pending) {
        setReplyTo(null);
        setEditing(m);
        return;
      }
    }
  };

  // Files dropped on the pane go to this thread's composer, as on the channel beside it (WEBMSG-16).
  const takesFiles = (e: DragEvent) =>
    canSend && !timedOutUntil && Array.from(e.dataTransfer?.types ?? []).includes('Files');
  const drag = {
    onDragOver: (e: DragEvent) => {
      if (takesFiles(e)) {
        e.preventDefault();
        setDragging(true);
      }
    },
    onDragLeave: (e: DragEvent) => {
      if (e.currentTarget === e.target) setDragging(false);
    },
    onDrop: (e: DragEvent) => {
      if (!takesFiles(e)) return;
      e.preventDefault();
      setDragging(false);
      composer.current?.addFiles(Array.from(e.dataTransfer?.files ?? []));
    },
  };
  return (
    <aside
      className="lng-thread-pane"
      data-expanded={fullView || undefined}
      aria-label={t('lounge.threadPane.label', { name })}
      {...drag}
    >
      <header className="lng-thread-head">
        <Icon name="list" size={20} />
        <h2 className="lng-thread-title">{name}</h2>
        {thread && (
          <Button
            size="sm"
            variant={thread.joined ? 'secondary' : 'primary'}
            onClick={() => void toggleFollow()}
            disabled={busy}
          >
            {thread.joined ? t('lounge.threadPane.following') : t('lounge.threadPane.follow')}
          </Button>
        )}
        {thread && <ThreadMembers threadId={threadId} count={thread.memberCount} />}
        {thread && (
          <DropdownMenu
            label={t('lounge.threadPane.menu')}
            placement="bottom-end"
            items={menu}
            trigger={
              <button
                type="button"
                className="lng-icon-btn"
                aria-label={t('lounge.threadPane.menu')}
                title={t('lounge.threadPane.menu')}
                data-muted={muted || undefined}
              >
                <Icon name="bell" size={20} />
              </button>
            }
          />
        )}
        <button
          type="button"
          className="lng-icon-btn"
          aria-label={t('lounge.threadPane.close')}
          onClick={close}
        >
          <Icon name="close" size={20} />
        </button>
      </header>
      {missing && !thread ? (
        <p className="lng-muted lng-thread-note" role="alert">
          {t('lounge.threadPane.missing')}
        </p>
      ) : (
        <>
          {thread?.archived && (
            <p className="lng-muted lng-thread-note" role="status">
              {t('lounge.threadPane.archived')}
            </p>
          )}
          <MessageList
            channelId={threadId}
            guildId={guildId}
            title={name}
            inThread
            onReply={(m) => {
              setEditing(null);
              setReplyTo(m);
            }}
            onEdit={(m) => {
              setReplyTo(null);
              setEditing(m);
            }}
            editingId={editing?.id}
            onCancelEdit={() => setEditing(null)}
          />
          <Composer
            key={threadId}
            ref={composer}
            channelId={threadId}
            guildId={guildId}
            target={name}
            canSend={canSend}
            timedOutUntil={timedOutUntil}
            slowmodeSeconds={thread?.slowmode}
            bypassSlowmode={
              perms
                ? perms.manageMessages || perms.manageChannels || !!perms.bypassSlowmode
                : !!(guild?.permissions.manageMessages || guild?.permissions.manageChannels)
            }
            replyTo={replyTo}
            onCancelReply={() => setReplyTo(null)}
            onEditLast={editLast}
          />
        </>
      )}
      {settingsOpen && thread && caps && (
        <ThreadSettingsDialog
          thread={thread}
          canEdit={caps.edit}
          canModerate={manageThreads}
          canDelete={caps.remove}
          onClose={() => setSettingsOpen(false)}
          onDeleted={() => {
            setSettingsOpen(false);
            close();
          }}
        />
      )}
      {tagsOpen && thread && (
        <ThreadTagsDialog
          thread={thread}
          canModerate={manageThreads}
          onClose={() => setTagsOpen(false)}
        />
      )}
      {dragging && (
        <div className="lng-drop" aria-hidden="true">
          <Icon name="upload" size={24} />
          <strong>{t('lounge.channelView.uploadTo', { target: name })}</strong>
        </div>
      )}
    </aside>
  );
}
