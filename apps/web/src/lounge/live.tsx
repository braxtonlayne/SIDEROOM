/**
 * Store-backed implementations of the Lounge data hooks (lounge/data.ts). Every hook here reads the
 * normalized store (src/store) and maps it to the view model. data.ts calls these unconditionally and
 * prefers the mock provider's values when one is present, so these only run in the live app.
 */
import { type ReactNode, useEffect, useMemo } from 'react';
import { DM_GUILD, connectGateway, disconnectGateway, rest, useStore } from '../store';
import { memberKey } from '../store/reducer';
import type * as S from '../store/types';
import type {
  Channel,
  DmChannel,
  Guild,
  LoungeActions,
  LoungeUser,
  Member,
  Message,
  MessagesState,
  Presence,
  RailEntry,
  Role,
  SendExtras,
  Snowflake,
} from './data';
import { usePermEngine, type PermEngine } from './permEngine';
import { applyMutes } from './shell/applyMutes';
import { findBridgedMember, useBridgedMembers } from './bridge/members';
import { useHiddenAuthors } from './shell/hiddenAuthors';
import { useNotifSettings } from './shell/notifSettings';
import { failWith, reportActionError } from './actionError';
import { claimTypedText } from './drafts';
import { markLoadFailed, useLoadFailed } from './loadFailures';
import {
  basePermissions,
  computeChannelPermissions,
  PERM,
  toDmChannel,
  toGuildPermissions,
  toLoungeChannel,
  toLoungeGuild,
  toLoungeMember,
  toLoungeMessage,
  toLoungePresence,
  toLoungeRole,
  toLoungeUser,
} from './liveMap';

const noop = () => {};
const ANON_USER: LoungeUser = { id: '', username: '', displayName: '' };
const EMPTY_MESSAGES: MessagesState = {
  messages: [],
  hasMore: false,
  loadingOlder: false,
  loading: false,
};

/** Lounge message objects are cached per store object so memoized rows skip unchanged messages. */
const messageCache = new WeakMap<S.Message, Message>();
const cachedMessage = (m: S.Message): Message => {
  let out = messageCache.get(m);
  if (!out) {
    out = toLoungeMessage(m);
    messageCache.set(m, out);
  }
  return out;
};

/** Everything the shell reads about guilds, channels, people and presence, derived in one pass. */
export interface LiveSnapshot {
  me: LoungeUser;
  users: Record<Snowflake, LoungeUser>;
  guilds: Guild[];
  rail: RailEntry[];
  channelsByGuild: Record<Snowflake, Channel[]>;
  dms: DmChannel[];
  rolesByGuild: Record<Snowflake, Role[]>;
  membersByGuild: Record<Snowflake, Member[]>;
  presence: Record<Snowflake, Presence>;
}

export interface SnapshotInput {
  currentUserId: string | null;
  users: Record<string, S.User>;
  guilds: Record<string, S.Guild>;
  guildOrder: string[];
  channels: Record<string, S.Channel>;
  channelIdsByGuild: Record<string, string[]>;
  roles: Record<string, S.Role>;
  roleIdsByGuild: Record<string, string[]>;
  members: Record<string, S.Member>;
  memberIdsByGuild: Record<string, string[]>;
  presences: Record<string, S.Presence>;
  readStates: Record<string, S.ReadState>;
  /** Shared Rust permission engine; without it channel permissions fall back to the guild level. */
  engine?: PermEngine | null;
}

const byPosition = (a: S.Channel, b: S.Channel) => (a.position ?? 0) - (b.position ?? 0);

const sameDeps = (a: readonly unknown[], b: readonly unknown[]) =>
  a.length === b.length && a.every((v, i) => v === b[i]);

/**
 * One server's channels with their computed permissions, reused while none of its inputs changed (K-22).
 * The permission engine runs per channel, so rebuilding every server's channels for an unrelated update (a
 * PRESENCE_UPDATE, of which a session in 60 servers gets one per server at connect) cost seconds.
 */
const guildChannelCache = new Map<
  string,
  { deps: unknown[]; out: { mapped: Channel[]; base: bigint } }
>();

/** Pure: builds the snapshot from raw store slices. */
export function buildLiveSnapshot(s: SnapshotInput): LiveSnapshot {
  const users: Record<Snowflake, LoungeUser> = {};
  for (const u of Object.values(s.users)) users[u.id] = toLoungeUser(u);
  const me = s.currentUserId && users[s.currentUserId] ? users[s.currentUserId]! : ANON_USER;

  const presence: Record<Snowflake, Presence> = {};
  for (const [id, p] of Object.entries(s.presences)) presence[id] = toLoungePresence(p);

  const channelsByGuild: Record<Snowflake, Channel[]> = {};
  const rolesByGuild: Record<Snowflake, Role[]> = {};
  const membersByGuild: Record<Snowflake, Member[]> = {};
  const guilds: Guild[] = [];

  for (const gid of s.guildOrder) {
    const g = s.guilds[gid];
    if (!g) continue;
    const roleObjs = (s.roleIdsByGuild[gid] ?? [])
      .map((id) => s.roles[id])
      .filter((r): r is S.Role => !!r);
    const roleById = new Map(roleObjs.map((r) => [r.id, r]));
    rolesByGuild[gid] = roleObjs.map(toLoungeRole).sort((a, b) => b.position - a.position);

    const viewer = s.currentUserId ? s.members[memberKey(gid, s.currentUserId)] : undefined;
    const deps = [
      g,
      viewer,
      s.roleIdsByGuild[gid],
      s.roles,
      s.channelIdsByGuild[gid],
      s.channels,
      s.readStates,
      s.currentUserId,
      s.engine,
    ];
    const hit = guildChannelCache.get(gid);
    const { mapped, base } =
      hit && sameDeps(hit.deps, deps) ? hit.out : guildChannels(s, gid, g, viewer, roleById);
    if (!hit || hit.out.mapped !== mapped)
      guildChannelCache.set(gid, { deps, out: { mapped, base } });
    channelsByGuild[gid] = mapped;

    const unread = mapped.some((c) => c.unread && !c.muted);
    const mentionCount = mapped.reduce((n, c) => n + c.mentionCount, 0);
    guilds.push(toLoungeGuild(g, toGuildPermissions(base), unread, mentionCount));

    const memberList: Member[] = [];
    for (const uid of s.memberIdsByGuild[gid] ?? []) {
      const m = s.members[memberKey(gid, uid)];
      const u = users[uid];
      if (m && u) memberList.push(toLoungeMember(m, u));
    }
    membersByGuild[gid] = memberList;
  }
  return finishSnapshot(
    s,
    me,
    users,
    presence,
    guilds,
    channelsByGuild,
    rolesByGuild,
    membersByGuild,
  );
}

function guildChannels(
  s: SnapshotInput,
  gid: string,
  g: S.Guild,
  viewer: S.Member | undefined,
  roleById: Map<string, S.Role>,
): { mapped: Channel[]; base: bigint } {
  const base = basePermissions(gid, g.owner_id, s.currentUserId ?? '', roleById, viewer?.roles);
  // Until the viewer's member object is loaded, the server decides; the composer stays enabled.
  const loaded = !!viewer || (!!g.owner_id && g.owner_id === s.currentUserId);
  const canSend = loaded ? (base & PERM.SEND_MESSAGES) === PERM.SEND_MESSAGES : true;
  const mapped = (s.channelIdsByGuild[gid] ?? [])
    .map((id) => s.channels[id])
    .filter((c): c is S.Channel => !!c)
    .sort(byPosition)
    .map((c) =>
      toLoungeChannel(
        c,
        gid,
        s.readStates[c.id],
        canSend,
        s.engine
          ? computeChannelPermissions(s.engine, {
              guildId: gid,
              ownerId: g.owner_id,
              viewerId: s.currentUserId ?? '',
              viewer,
              roleById,
              channel: c,
            })
          : undefined,
        roleById.get(gid)?.permissions,
      ),
    );
  // Without the @everyone role nothing computed means anything: hide nothing until it is here.
  return { mapped: roleById.has(gid) ? viewableChannels(mapped) : mapped, base };
}

/**
 * D-1056: the channels the viewer may see. A channel whose permissions are unknown stays. A category stays
 * with a visible child, or for someone who can see it and manage channels.
 */
function viewableChannels(all: Channel[]): Channel[] {
  const hidden = (c: Channel) => c.permissions?.view === false;
  const parents = new Set(
    all.filter((c) => c.type !== 'category' && !hidden(c)).map((c) => c.parentId),
  );
  return all.filter((c) => {
    if (c.type !== 'category') return !hidden(c);
    if (parents.has(c.id) || !c.permissions) return true;
    return c.permissions.view && c.permissions.manageChannels;
  });
}

function finishSnapshot(
  s: SnapshotInput,
  me: LoungeUser,
  users: Record<Snowflake, LoungeUser>,
  presence: Record<Snowflake, Presence>,
  guilds: Guild[],
  channelsByGuild: Record<Snowflake, Channel[]>,
  rolesByGuild: Record<Snowflake, Role[]>,
  membersByGuild: Record<Snowflake, Member[]>,
): LiveSnapshot {
  // Direct messages live under the '@me' pseudo guild, newest activity first.
  const dms: DmChannel[] = [];
  for (const id of s.channelIdsByGuild[DM_GUILD] ?? []) {
    const c = s.channels[id];
    if (c && (c.type === 1 || c.type === 3)) dms.push(toDmChannel(c, s.readStates[c.id]));
  }
  dms.sort((a, b) =>
    a.lastMessageAt < b.lastMessageAt ? 1 : a.lastMessageAt > b.lastMessageAt ? -1 : 0,
  );

  return {
    me,
    users,
    guilds,
    rail: s.guildOrder
      .filter((gid) => s.guilds[gid])
      .map((guildId): RailEntry => ({ kind: 'guild', guildId })),
    channelsByGuild,
    dms,
    rolesByGuild,
    membersByGuild,
    presence,
  };
}

/**
 * The last snapshot, shared by every hook instance (K-22): `useMemo` is per component, and about a hundred
 * components read the Lounge data hooks, so each store update rebuilt the snapshot once per component.
 */
let shared: { deps: unknown[]; snap: LiveSnapshot } | null = null;

/** Subscribes to the slices the snapshot reads and rebuilds it only when one of them changes. */
export function useLiveSnapshot(): LiveSnapshot {
  const currentUserId = useStore((s) => s.currentUserId);
  const users = useStore((s) => s.users);
  const guilds = useStore((s) => s.guilds);
  const guildOrder = useStore((s) => s.guildOrder);
  const channels = useStore((s) => s.channels);
  const channelIdsByGuild = useStore((s) => s.channelIdsByGuild);
  const roles = useStore((s) => s.roles);
  const roleIdsByGuild = useStore((s) => s.roleIdsByGuild);
  const members = useStore((s) => s.members);
  const memberIdsByGuild = useStore((s) => s.memberIdsByGuild);
  const presences = useStore((s) => s.presences);
  const readStates = useStore((s) => s.readStates);
  const mutes = useNotifSettings((s) => s.byGuild);
  const engine = usePermEngine();
  return useMemo(() => {
    const deps = [
      currentUserId,
      users,
      guilds,
      guildOrder,
      channels,
      channelIdsByGuild,
      roles,
      roleIdsByGuild,
      members,
      memberIdsByGuild,
      presences,
      readStates,
      mutes,
      engine,
    ];
    if (shared && sameDeps(shared.deps, deps)) return shared.snap;
    const snap = applyMutes(
      buildLiveSnapshot({
        currentUserId,
        users,
        guilds,
        guildOrder,
        channels,
        channelIdsByGuild,
        roles,
        roleIdsByGuild,
        members,
        memberIdsByGuild,
        presences,
        readStates,
        engine,
      }),
      mutes,
    );
    shared = { deps, snap };
    return snap;
  }, [
    currentUserId,
    users,
    guilds,
    guildOrder,
    channels,
    channelIdsByGuild,
    roles,
    roleIdsByGuild,
    members,
    memberIdsByGuild,
    presences,
    readStates,
    mutes,
    engine,
  ]);
}

/**
 * Loads a guild's channels and roles over REST when only the READY stub is known. A failure is shown in the
 * channel list (SEC-AUD-046, D-577: no toast for a load the member did not start) and loaded again on Try
 * again or when the browser comes back online (`loadFailures.ts`).
 */
export function useEnsureGuild(guildId: string | undefined, active: boolean) {
  const loaded = useStore((s) => (guildId ? s.channelIdsByGuild[guildId] !== undefined : true));
  const failed = useLoadFailed('server', guildId);
  useEffect(() => {
    if (!active || !guildId || guildId === DM_GUILD || loaded || failed) return;
    useStore
      .getState()
      .loadGuild(guildId)
      .catch(() => markLoadFailed('server', guildId));
  }, [active, guildId, loaded, failed]);
}

/** Loads a guild's member list once per guild; a failure is shown in the member list (as above). */
export function useEnsureMembers(guildId: string | undefined, active: boolean) {
  // A list that member events alone started is not the roster.
  const loaded = useStore((s) =>
    guildId ? s.memberIdsByGuild[guildId] !== undefined && !s.partialMemberLists[guildId] : true,
  );
  const failed = useLoadFailed('members', guildId);
  useEffect(() => {
    if (!active || !guildId || guildId === DM_GUILD || loaded || failed) return;
    useStore
      .getState()
      .loadMembers(guildId)
      .catch(() => markLoadFailed('members', guildId));
  }, [active, guildId, loaded, failed]);
}

export function useLiveMessages(channelId: string | undefined, active: boolean): MessagesState {
  const win = useStore((s) => (channelId ? s.windows[channelId] : undefined));
  const byId = useStore((s) => s.messages);
  // READY (fresh page load or reconnect) keeps the cached history but marks it stale (K-22): load again.
  const hasWindow = win !== undefined;
  const stale = win?.stale === true;
  const unloaded = win?.unloaded === true;
  const epoch = win?.epoch;
  useEffect(() => {
    if (active && channelId) void useStore.getState().loadInitialMessages(channelId);
  }, [active, channelId, hasWindow, stale, unloaded, epoch]);
  // A tab left open for a day holds file URLs that have run out: coming back to it reads them again.
  useEffect(() => {
    if (!active || !channelId) return;
    const onShow = () => {
      const s = useStore.getState();
      if (document.visibilityState === 'visible' && s.windows[channelId]?.ids.length)
        void s.loadInitialMessages(channelId);
    };
    document.addEventListener('visibilitychange', onShow);
    return () => document.removeEventListener('visibilitychange', onShow);
  }, [active, channelId]);
  return useMemo(() => {
    if (!win) return EMPTY_MESSAGES;
    const messages = [...win.ids, ...win.pending]
      .map((id) => byId[id])
      .filter((m): m is S.Message => m !== undefined)
      .map(cachedMessage);
    return {
      messages,
      hasMore: win.hasMoreBefore,
      loadingOlder: win.loading && win.ids.length > 0,
      loading: win.loading && win.ids.length === 0,
      atLatest: win.atLatest,
      error: win.error,
    };
  }, [win, byId]);
}

/** Users typing in a channel now (not the viewer). Expired entries are pruned by a timer. */
export function useLiveTypingIds(channelId: string | undefined): Snowflake[] {
  const typing = useStore((s) => (channelId ? s.typing[channelId] : undefined));
  const users = useStore((s) => s.users);
  const pruneTyping = useStore((s) => s.pruneTyping);
  // A Discord typer of a bridged server is not in `users`; the bridged members vouch for them.
  const bridged = useBridgedMembers((s) => s.byGuild);
  // A blocked or ignored account is not named in the typing line (D-730); the store keeps its entry.
  const hidden = useHiddenAuthors();
  useEffect(() => {
    if (!typing?.length) return;
    const next = Math.min(...typing.map((t) => t.expires_at));
    const timer = setTimeout(() => pruneTyping(), Math.max(0, next - Date.now()) + 5);
    return () => clearTimeout(timer);
  }, [typing, pruneTyping]);
  return useMemo(() => {
    const now = Date.now();
    return (typing ?? [])
      .filter(
        (t) =>
          t.expires_at > now &&
          !hidden.blocked.has(t.user_id) &&
          !hidden.ignored.has(t.user_id) &&
          (users[t.user_id] || findBridgedMember(t.user_id)),
      )
      .map((t) => t.user_id);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [typing, users, bridged, hidden]);
}

export function useLivePresence(userId: Snowflake): Presence {
  const p = useStore((s) => (userId ? s.presences[userId] : undefined));
  return useMemo(() => toLoungePresence(p), [p]);
}

/** View-model send extras to the wire shape. */
export function toPostExtras(x: SendExtras): rest.PostExtras {
  return {
    ...(x.attachments?.length
      ? {
          attachments: x.attachments.map((a) => ({
            id: a.id,
            uploaded_filename: a.uploadedFilename,
            ...(a.description ? { description: a.description } : {}),
            ...(a.durationSecs ? { duration_secs: a.durationSecs } : {}),
            ...(a.waveform ? { waveform: a.waveform } : {}),
          })),
        }
      : {}),
    ...(x.poll
      ? {
          poll: {
            question: { text: x.poll.question },
            answers: x.poll.answers.map((a) => ({
              poll_media: { text: a.text, ...(a.emoji ? { emoji: { name: a.emoji } } : {}) },
            })),
            duration: x.poll.durationHours,
            allow_multiselect: x.poll.multi,
          },
        }
      : {}),
    ...(x.mentionRepliedUser === false ? { allow_reply_ping: false } : {}),
    ...(x.flags ? { flags: x.flags } : {}),
    ...(x.stickerIds?.length ? { sticker_ids: x.stickerIds } : {}),
    ...(x.tts ? { tts: true } : {}),
  };
}

/** Actions are plain functions over the store, so one object serves the whole app. */
export const LIVE_ACTIONS: LoungeActions = {
  sendMessage(channelId, content, replyToId, extras) {
    useStore
      .getState()
      .sendMessage(channelId, content, replyToId ?? null, extras ? toPostExtras(extras) : undefined)
      .catch(noop);
  },
  deleteMessage(channelId, messageId) {
    useStore
      .getState()
      .deleteMessage(channelId, messageId)
      .catch(failWith('lounge.actionError.delete'));
  },
  pinMessage(channelId, messageId, pinned) {
    useStore
      .getState()
      .pinMessage(channelId, messageId, pinned)
      .catch(failWith(pinned ? 'lounge.actionError.pin' : 'lounge.actionError.unpin'));
  },
  forwardMessage(source, targets, note) {
    const st = useStore.getState();
    for (const target of targets) {
      st.forwardMessage(target, source)
        .then(() => {
          if (note) st.sendMessage(target, note, null).catch(noop);
        })
        .catch(failWith('lounge.actionError.forward'));
    }
  },
  votePoll(channelId, messageId, answerId, add) {
    useStore
      .getState()
      .votePoll(channelId, messageId, answerId, add)
      .catch(failWith('lounge.actionError.vote'));
  },
  endPoll(channelId, messageId) {
    useStore.getState().endPoll(channelId, messageId).catch(failWith('lounge.actionError.endPoll'));
  },
  retryMessage(channelId, messageId) {
    const nonce = useStore.getState().messages[messageId]?.local?.nonce;
    if (nonce) useStore.getState().retryMessage(channelId, nonce).catch(noop);
  },
  discardMessage(channelId, messageId) {
    const nonce = useStore.getState().messages[messageId]?.local?.nonce;
    if (nonce) useStore.getState().discardMessage(channelId, nonce);
  },
  editMessage(channelId, messageId, content) {
    return useStore
      .getState()
      .editMessage(channelId, messageId, content)
      .then(
        () => true,
        () => {
          reportActionError('lounge.actionError.edit');
          return false;
        },
      );
  },
  loadOlder(channelId) {
    void useStore.getState().loadOlderMessages(channelId);
  },
  loadNewer(channelId) {
    void useStore.getState().loadNewerMessages(channelId);
  },
  markUnread(channelId, messageId) {
    return useStore.getState().markUnread(channelId, messageId);
  },
  releaseUnread(channelId) {
    useStore.getState().releaseAck(channelId);
  },
  markRead(channelId) {
    useStore.getState().markChannelsRead([channelId]);
  },
  markGuildRead(guildId) {
    useStore.getState().markGuildRead(guildId);
  },
  toggleReaction(channelId, messageId, emoji) {
    useStore
      .getState()
      .toggleReaction(channelId, messageId, emoji)
      .catch(failWith('lounge.actionError.react'));
  },
  startTyping(channelId) {
    rest.postTyping(channelId).catch(noop);
  },
  revealMessage(channelId, messageId) {
    void useStore.getState().loadAroundMessage(channelId, messageId);
  },
  jumpToPresent(channelId) {
    void useStore.getState().jumpToPresent(channelId);
  },
  reloadMessages(channelId) {
    void useStore.getState().loadInitialMessages(channelId);
  },
};

/** Opens the gateway for as long as the Lounge is mounted (one connection per page). */
export function LiveDataConnection({ children }: { children: ReactNode }) {
  useEffect(() => {
    const offOwner = useStore.subscribe((s, prev) => {
      if (s.currentUserId && s.currentUserId !== prev.currentUserId)
        claimTypedText(s.currentUserId);
    });
    connectGateway();
    return () => {
      offOwner();
      disconnectGateway();
    };
  }, []);
  return <>{children}</>;
}
