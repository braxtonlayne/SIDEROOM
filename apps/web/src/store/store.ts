// FND-API-008: Zustand store. Data is normalized by id; per-channel message windows hold order.
import { create } from 'zustand';
import {
  type StoreData,
  removeFromWindowState,
  cmpId,
  emptyData,
  emptyWindow,
  mergeIds,
  pendingId,
  putServerMessage,
  reduceDispatch,
  reduceGuildCreate,
  reduceGuildPeople,
} from './reducer';
import { jumpingTo, readingAt } from './reading';
import * as rest from './rest';
import { emitDispatch } from './events';
import type { Channel, ConnectionStatus, Message, MessageReaction, MessageWindow } from './types';

type Obj = Record<string, unknown>;

/** Members asked for in one REST page (`GET /guilds/{id}/members`). */
const MEMBER_PAGE = 1000;

/** Servers whose members and presences are indexed per timer tick after a big READY (K-22). */
export const PEOPLE_CHUNK = 6;

/**
 * Index the members and presences of servers one chunk at a time, yielding to the browser in between, so a
 * session in many servers paints its first channel before the member lists are filled in.
 */
function indexPeople(
  people: { guild: string; members?: Obj[]; presences?: Obj[] }[],
  set: (f: (s: StoreData) => Partial<StoreData>) => void,
  /** Presences right after the burst: a person whose entry changed since got a newer PRESENCE_UPDATE. */
  baseline: StoreData['presences'],
  /** People whose PRESENCE_UPDATE came in the same burst, after the server's lists were sent. */
  live: ReadonlySet<string>,
): void {
  if (!people.length) return;
  const presenceUser = (p: Obj) =>
    (p.user as { id?: string } | undefined)?.id ?? (p.user_id as string | undefined);
  let at = 0;
  const step = () => {
    const chunk = people.slice(at, at + PEOPLE_CHUNK);
    at += PEOPLE_CHUNK;
    set((s) => {
      let cur: StoreData = s;
      let out: Partial<StoreData> = {};
      for (const p of chunk) {
        // The server may have been left while its people waited.
        if (!cur.guilds[p.guild]) continue;
        // The server's presence list is from connect time; never let it undo a live update.
        const presences = p.presences?.filter((x) => {
          const id = presenceUser(x);
          return !id || (!live.has(id) && cur.presences[id] === baseline[id]);
        });
        const part = reduceGuildPeople(cur, p.guild, p.members, presences);
        out = { ...out, ...part };
        cur = { ...cur, ...part };
      }
      return out;
    });
    if (at < people.length) setTimeout(step, 0);
  };
  setTimeout(step, 0);
}

/** Minimum gap between two read-state acks for one channel (Q128). */
export const ACK_THROTTLE_MS = 1000;
const ackTimers = new Map<string, ReturnType<typeof setTimeout>>();
const lastAckAt = new Map<string, number>();
/** Channels the viewer marked unread: acks stay off until they leave the channel (LNG-MSGUI-026). */
const heldAcks = new Set<string>();
/** The newest message each waiting ack covers: what was on screen when it was asked for. */
const queuedAcks = new Map<string, string>();

/** Extras of messages still being delivered, kept so a retry re-sends them. */
const sentExtras = new Map<string, rest.PostExtras>();

/**
 * The newest fetch that replaces a channel's window (the newest page, or a jump). An answer to an
 * older one is dropped: it describes a window that no longer exists.
 */
const windowFetch = new Map<string, number>();
let fetches = 0;
function newWindowFetch(channelId: string): number {
  windowFetch.set(channelId, ++fetches);
  return fetches;
}

/** Signed file URLs last a day from the answer that carried them; read again an hour before that. */
const LINKS_LAST_MS = 23 * 60 * 60 * 1000;

/**
 * The window's file URLs (`?ex=`) have run out. Judged by when this client fetched the window, never
 * by comparing `ex` with the device clock, which may be wrong.
 */
function linksRanOut(s: StoreData, w: MessageWindow): boolean {
  if (w.fetchedAt === undefined || Date.now() - w.fetchedAt < LINKS_LAST_MS) return false;
  return w.ids.some((id) => s.messages[id]?.attachments?.some((a) => /[?&]ex=\d/.test(a.url)));
}

/** The newest message an explicit "mark as read" covers, loaded or not. */
function newestKnown(s: StoreData, channelId: string): string | undefined {
  const last = s.channels[channelId]?.last_message_id ?? undefined;
  const loaded = s.windows[channelId]?.ids.at(-1);
  return loaded && (!last || cmpId(loaded, last) > 0) ? loaded : last;
}

const reactionKey = (r: MessageReaction) => r.emoji.name ?? r.emoji.id ?? '';

/** In-flight de-duplication for keyed loads (the promise is shared until it settles). */
const inflight = new Map<string, Promise<void>>();
function once(key: string, run: () => Promise<void>): Promise<void> {
  const pending = inflight.get(key);
  if (pending) return pending;
  const p = run().finally(() => inflight.delete(key));
  inflight.set(key, p);
  return p;
}

/** Optimistic poll vote: single-choice polls move the vote, multi-choice add or remove one answer. */
function withVote(m: Message, answerId: number, add: boolean): Message {
  const poll = m.poll;
  if (!poll?.results) return m;
  const counts = poll.results.answer_counts.map((c) => {
    if (c.id === answerId) {
      return { ...c, count: Math.max(0, c.count + (add ? 1 : -1)), me_voted: add };
    }
    if (add && !poll.allow_multiselect && c.me_voted) {
      return { ...c, count: Math.max(0, c.count - 1), me_voted: false };
    }
    return c;
  });
  return { ...m, poll: { ...poll, results: { ...poll.results, answer_counts: counts } } };
}

/** Optimistic reaction change; the server result is not needed to render the toggle. */
function withReaction(m: Message, emoji: string, add: boolean): Message {
  const list = [...(m.reactions ?? [])];
  const i = list.findIndex((r) => reactionKey(r) === emoji);
  const cur = list[i];
  if (add) {
    if (cur) list[i] = { ...cur, count: cur.count + 1, me: true };
    else list.push({ emoji: { id: null, name: emoji }, count: 1, me: true });
  } else if (cur) {
    if (cur.count <= 1) list.splice(i, 1);
    else list[i] = { ...cur, count: cur.count - 1, me: false };
  }
  return { ...m, reactions: list };
}

export interface StoreActions {
  setConnection: (s: ConnectionStatus) => void;
  /** Feed one gateway dispatch (called by the gateway client). */
  applyDispatch: (event: string, data: unknown) => void;
  /**
   * Feed a burst of dispatches (READY, then one GUILD_CREATE per server) as ONE store update (K-22): the
   * screens render once for the whole burst instead of once per server. With `deferPeople` the members and
   * presences that came with a GUILD_CREATE are indexed a moment later, a few servers at a time, so the first
   * paint (servers, channels, roles) does not wait for them.
   */
  applyDispatches: (
    batch: { event: string; data: unknown }[],
    opts?: { deferPeople?: boolean },
  ) => void;
  /** Drop expired typing entries. */
  pruneTyping: (now?: number) => void;
  loadGuilds: () => Promise<void>;
  /** Fetch guild, channels and roles over REST (for guilds not yet hydrated by GUILD_CREATE). */
  loadGuild: (guildId: string) => Promise<void>;
  /**
   * Fetch the member list over REST. `replace`: the answer is the whole roster, so members who are not in it
   * any more are dropped (a resync, D-646); the default merges.
   */
  loadMembers: (guildId: string, opts?: { replace?: boolean }) => Promise<void>;
  loadInitialMessages: (channelId: string) => Promise<void>;
  loadOlderMessages: (channelId: string) => Promise<void>;
  /** In a jumped-to window: fetch the page after the newest loaded message (LNG-MSGUI-001). */
  loadNewerMessages: (channelId: string) => Promise<void>;
  /** Optimistic send; `replyToId` makes it a reply. */
  sendMessage: (
    channelId: string,
    content: string,
    replyToId?: string | null,
    extras?: rest.PostExtras,
  ) => Promise<Message>;
  retryMessage: (channelId: string, nonce: string) => Promise<Message>;
  discardMessage: (channelId: string, nonce: string) => void;
  editMessage: (channelId: string, messageId: string, content: string) => Promise<Message>;
  /** DELETE the message; it leaves the window at once (rolled back on failure). */
  deleteMessage: (channelId: string, messageId: string) => Promise<void>;
  /** Drops a message from this client only (ephemeral app replies: "Dismiss message"). */
  dismissLocalMessage: (channelId: string, messageId: string) => void;
  pinMessage: (channelId: string, messageId: string, pinned: boolean) => Promise<void>;
  /** Cast or withdraw the viewer's poll vote (optimistic). */
  votePoll: (channelId: string, messageId: string, answerId: number, add: boolean) => Promise<void>;
  endPoll: (channelId: string, messageId: string) => Promise<void>;
  /** Forward a message to another channel. */
  forwardMessage: (
    targetChannelId: string,
    source: { channelId: string; messageId: string; guildId?: string },
  ) => Promise<Message>;
  /**
   * Mark the channel read up to its newest loaded message. Throttled to one POST per second per
   * channel; a call inside the window is sent once the window ends (trailing).
   */
  ackChannel: (channelId: string) => void;
  /**
   * The viewer asked for "mark as read": read up to the newest message, whether or not the channel
   * was ever opened. Also ends a Mark Unread hold.
   */
  markChannelsRead: (channelIds: string[]) => void;
  /** "Mark as read" for a whole server. */
  markGuildRead: (guildId: string) => void;
  /**
   * Mark Unread: set the read marker to the message before `messageId` (optimistic) and hold automatic
   * acks for the channel. Resolves with the id the marker was set to.
   */
  markUnread: (channelId: string, messageId: string) => Promise<string>;
  /** Let automatic acks resume (called when the viewer leaves the channel). */
  releaseAck: (channelId: string) => void;
  /** Add or remove the signed-in user's reaction (optimistic; rolled back on failure). */
  toggleReaction: (channelId: string, messageId: string, emoji: string) => Promise<void>;
  /** POST /guilds, then hydrate the new guild (channels, roles) into the store. */
  createGuild: (
    name: string,
    template?: string,
    icon?: string | null,
  ) => Promise<rest.GuildWithChannels>;
  /** POST /invites/{code}, then load the joined guild. Resolves with the accepted invite. */
  acceptInvite: (code: string) => Promise<rest.Invite>;
  /** POST /guilds/{id}/channels; the channel is added to the store without waiting for the gateway. */
  createChannel: (guildId: string, body: rest.CreateChannelBody) => Promise<Channel>;
  /** Make sure `messageId` is in the channel window, loading the page around it when it is not. */
  loadAroundMessage: (channelId: string, messageId: string) => Promise<void>;
  /** Drop the loaded window and reload the newest page (leaves a "jump to message" view). */
  jumpToPresent: (channelId: string) => Promise<void>;
}

export interface StoreState extends StoreData, StoreActions {
  connection: ConnectionStatus;
}

/**
 * Read `sr_max_upload_bytes` again after `SR_ENTITLEMENT_UPDATE` (D-238): the `guild` shape names the server
 * (`guild_id`); the `user` shape (a Patron perk granted or lost) touches every server and the DMs.
 */
async function refreshUploadLimits(data: unknown): Promise<void> {
  const d = (data ?? {}) as { type?: string; guild_id?: string };
  const keep = (id: string, limit: number | undefined) =>
    useStore.setState((s) => {
      const g = s.guilds[id];
      return g ? { guilds: { ...s.guilds, [id]: { ...g, sr_max_upload_bytes: limit } } } : {};
    });
  const one = async (id: string) => {
    try {
      keep(id, (await rest.fetchGuild(id)).sr_max_upload_bytes);
    } catch {
      // Offline: the next visit to the server reads it again.
    }
  };
  if (d.type === 'guild' && d.guild_id) {
    await one(d.guild_id);
    return;
  }
  const ids = Object.keys(useStore.getState().guilds);
  for (let i = 0; i < ids.length; i += 4) await Promise.all(ids.slice(i, i + 4).map(one));
  try {
    const dms = await rest.fetchDmChannels();
    useStore.setState((s) => {
      const channels = { ...s.channels };
      for (const c of dms) {
        const cur = channels[c.id];
        if (cur) channels[c.id] = { ...cur, sr_max_upload_bytes: c.sr_max_upload_bytes };
      }
      return { channels };
    });
  } catch {
    // Same: read again when the conversation is opened.
  }
}

let nonceCounter = 0;
const newNonce = () => `${Date.now().toString(36)}${(nonceCounter++).toString(36)}`;

export const useStore = create<StoreState>()((set, get) => {
  /**
   * Whether the answer to a history request is still wanted: no newer fetch replaced the window, and
   * no reconnect made it stale (or dropped it) since. Call after the window is marked loading.
   */
  const stillWanted = (channelId: string) => {
    const fetch = windowFetch.get(channelId);
    const epoch = get().windows[channelId]?.epoch;
    return () => {
      const w = get().windows[channelId];
      return windowFetch.get(channelId) === fetch && !!w && w.epoch === epoch;
    };
  };

  const patchWindow = (channelId: string, patch: Partial<MessageWindow>) =>
    set((s) => ({
      windows: {
        ...s.windows,
        [channelId]: { ...(s.windows[channelId] ?? emptyWindow()), ...patch },
      },
    }));

  const ingest = (s: StoreState, list: Message[]) => {
    const users = { ...s.users };
    const messages = { ...s.messages };
    for (const m of list) {
      users[m.author.id] = { ...users[m.author.id], ...m.author };
      messages[m.id] = { ...messages[m.id], ...m };
    }
    return { users, messages };
  };

  const deliver = async (
    channelId: string,
    content: string,
    nonce: string,
    replyToId: string | null,
    extras?: rest.PostExtras,
  ): Promise<Message> => {
    const pid = pendingId(nonce);
    if (extras) sentExtras.set(nonce, extras);
    try {
      const msg = await rest.postMessage(channelId, content, nonce, replyToId, extras);
      sentExtras.delete(nonce);
      // The gateway may already have reconciled; putServerMessage is idempotent.
      set((s) => {
        const w = s.windows[channelId];
        const messages = { ...s.messages };
        delete messages[pid];
        const base: StoreData = {
          ...s,
          messages,
          windows: w
            ? { ...s.windows, [channelId]: { ...w, pending: w.pending.filter((p) => p !== pid) } }
            : s.windows,
        };
        return putServerMessage(base, { ...msg, nonce });
      });
      return msg;
    } catch (e) {
      set((s) => {
        const m = s.messages[pid];
        if (!m) return {};
        const error = e instanceof Error ? e.message : 'failed';
        return {
          messages: { ...s.messages, [pid]: { ...m, local: { status: 'failed', nonce, error } } },
        };
      });
      throw e;
    }
  };

  return {
    ...emptyData(),
    connection: 'idle',
    setConnection: (connection) => set({ connection }),
    applyDispatch: (event, data) => {
      set((s) => reduceDispatch(s, event, data));
      emitDispatch(event, data);
      // D-238: the upload limit is REST-only, so a changed entitlement is fetched again.
      if (event === 'SR_ENTITLEMENT_UPDATE') void refreshUploadLimits(data);
      // D-646: after a resync the member list of a server that had one loaded is read again, as a replacement.
      if (event === 'SR_RESYNC') {
        const d = (data ?? {}) as Obj;
        const guildId = typeof d.guild_id === 'string' ? d.guild_id : '';
        if (d.scope === 'guild' && guildId && get().memberIdsByGuild[guildId]) {
          get()
            .loadMembers(guildId, { replace: true })
            .catch(() => undefined);
        }
      }
    },
    applyDispatches: (batch, opts) => {
      const people: { guild: string; members?: Obj[]; presences?: Obj[] }[] = [];
      set((s) => {
        let cur: StoreData = s;
        let out: Partial<StoreData> = {};
        for (const { event, data } of batch) {
          let part: Partial<StoreData>;
          if (opts?.deferPeople && event === 'GUILD_CREATE') {
            const d = (data ?? {}) as Obj;
            part = reduceGuildCreate(cur, d);
            if (d.members || d.presences)
              people.push({
                guild: String(d.id),
                members: d.members as Obj[] | undefined,
                presences: d.presences as Obj[] | undefined,
              });
          } else {
            part = reduceDispatch(cur, event, data);
          }
          out = { ...out, ...part };
          cur = { ...cur, ...part };
        }
        return out;
      });
      for (const { event, data } of batch) emitDispatch(event, data);
      const live = new Set<string>();
      for (const { event, data } of batch) {
        if (event !== 'PRESENCE_UPDATE') continue;
        const d = (data ?? {}) as Obj;
        const id = (d.user as { id?: string } | undefined)?.id ?? (d.user_id as string | undefined);
        if (id) live.add(id);
      }
      indexPeople(people, set, get().presences, live);
    },
    pruneTyping: (now = Date.now()) =>
      set((s) => {
        let changed = false;
        const typing: StoreData['typing'] = {};
        for (const [cid, list] of Object.entries(s.typing)) {
          const live = list.filter((t) => t.expires_at > now);
          if (live.length !== list.length) changed = true;
          if (live.length) typing[cid] = live;
        }
        return changed ? { typing } : {};
      }),

    loadGuilds: async () => {
      const list = await rest.fetchGuilds();
      set((s) => {
        const guilds = { ...s.guilds };
        for (const g of list) guilds[g.id] = { ...guilds[g.id], ...g, unavailable: false };
        return { guilds, guildOrder: [...new Set([...list.map((g) => g.id), ...s.guildOrder])] };
      });
    },

    // Several Lounge components may ask for the same guild in one commit: share one request.
    loadGuild: (guildId) =>
      once(`guild:${guildId}`, async () => {
        const [guild, channels, roles] = await Promise.all([
          rest.fetchGuild(guildId),
          rest.fetchChannels(guildId),
          rest.fetchRoles(guildId),
        ]);
        get().applyDispatch('GUILD_CREATE', { ...guild, channels, roles });
      }),

    loadMembers: (guildId, opts) =>
      once(`members:${guildId}${opts?.replace ? ':replace' : ''}`, async () => {
        const members = await rest.fetchMembers(guildId, MEMBER_PAGE);
        // A full page may be only the start of a big server: never replace with part of a roster.
        const replace = opts?.replace === true && members.length < MEMBER_PAGE;
        get().applyDispatch('GUILD_MEMBERS_CHUNK', {
          guild_id: guildId,
          members,
          ...(replace ? { sr_replace: true } : {}),
        });
      }),

    loadInitialMessages: async (channelId) => {
      const w = get().windows[channelId];
      const ranOut = !!w && linksRanOut(get(), w);
      // A window kept from an earlier session (stale) is shown as it is and fetched again, and so is
      // one whose pictures and files stopped loading.
      if (w?.loading || (w && w.ids.length > 0 && !w.stale && !w.unloaded && !ranOut)) return;
      // Someone reading old messages gets the same place back, not the newest page.
      const place =
        jumpingTo.get(channelId) ??
        (w && (w.stale || ranOut)
          ? (readingAt.get(channelId) ??
            (w.atLatest ? undefined : w.ids[Math.floor(w.ids.length / 2)]))
          : undefined);
      newWindowFetch(channelId);
      patchWindow(channelId, {
        loading: true,
        error: null,
        buffer: [],
        ...(ranOut ? { stale: true } : {}),
      });
      const wanted = stillWanted(channelId);
      try {
        let list = place ? await rest.fetchMessagesAround(channelId, place) : [];
        const around = list.length > 0;
        if (!around) list = await rest.fetchMessages(channelId);
        if (!wanted()) return;
        jumpingTo.delete(channelId);
        set((s) => {
          const cur = s.windows[channelId] ?? emptyWindow();
          const fresh = list.map((m) => m.id).sort(cmpId);
          // Fewer than half a page after the place means the newest message is among them.
          const atLatest =
            !around ||
            fresh.filter((id) => cmpId(id, place!) > 0).length < Math.floor(rest.PAGE_SIZE / 2);
          // Messages that arrived while the page was on its way may not be in it.
          const oldest = fresh[0];
          const arrived = atLatest
            ? (cur.buffer ?? []).filter((id) => !oldest || cmpId(id, oldest) >= 0)
            : [];
          // A stale window may hold messages that were deleted meanwhile: the fetched page replaces
          // it. Otherwise this is the first load and there is nothing to lose.
          const ids = cur.stale ? mergeIds(fresh, arrived) : mergeIds(cur.ids, fresh);
          const messages = { ...s.messages };
          if (cur.stale) for (const id of cur.ids) if (!ids.includes(id)) delete messages[id];
          return {
            ...ingest({ ...s, messages }, list),
            windows: {
              ...s.windows,
              [channelId]: {
                ...cur,
                ids,
                hasMoreBefore: around || list.length >= rest.PAGE_SIZE,
                atLatest,
                loading: false,
                error: null,
                stale: false,
                unloaded: false,
                buffer: undefined,
                fetchedAt: Date.now(),
              },
            },
          };
        });
      } catch (e) {
        if (!wanted()) return;
        jumpingTo.delete(channelId);
        patchWindow(channelId, {
          loading: false,
          error: e instanceof Error ? e.message : 'Failed to load messages',
          buffer: undefined,
        });
      }
    },

    loadOlderMessages: async (channelId) => {
      const w = get().windows[channelId];
      const oldest = w?.ids[0];
      if (!w || w.loading || !w.hasMoreBefore || !oldest) return;
      patchWindow(channelId, { loading: true, error: null });
      const wanted = stillWanted(channelId);
      try {
        const list = await rest.fetchMessages(channelId, { before: oldest });
        if (!wanted()) return;
        set((s) => {
          const cur = s.windows[channelId] ?? emptyWindow();
          return {
            ...ingest(s, list),
            windows: {
              ...s.windows,
              [channelId]: {
                ...cur,
                ids: mergeIds(
                  list.map((m) => m.id),
                  cur.ids,
                ),
                hasMoreBefore: list.length >= rest.PAGE_SIZE,
                loading: false,
              },
            },
          };
        });
      } catch (e) {
        if (!wanted()) return;
        patchWindow(channelId, {
          loading: false,
          error: e instanceof Error ? e.message : 'Failed to load messages',
        });
      }
    },

    loadNewerMessages: async (channelId) => {
      const w = get().windows[channelId];
      const newest = w?.ids.at(-1);
      if (!w || w.atLatest || w.loading || !newest) return;
      patchWindow(channelId, { loading: true, error: null, buffer: [] });
      const wanted = stillWanted(channelId);
      try {
        const list = await rest.fetchMessages(channelId, { after: newest });
        if (!wanted()) return;
        set((s) => {
          const cur = s.windows[channelId] ?? emptyWindow();
          // A short page means the newest message is loaded: live appends resume.
          const atLatest = list.length < rest.PAGE_SIZE;
          const arrived = atLatest ? (cur.buffer ?? []) : [];
          return {
            ...ingest(s, list),
            windows: {
              ...s.windows,
              [channelId]: {
                ...cur,
                ids: mergeIds(cur.ids, [...list.map((m) => m.id), ...arrived]),
                atLatest,
                loading: false,
                buffer: undefined,
              },
            },
          };
        });
      } catch (e) {
        if (!wanted()) return;
        patchWindow(channelId, {
          loading: false,
          error: e instanceof Error ? e.message : 'Failed to load messages',
          buffer: undefined,
        });
      }
    },

    sendMessage: (channelId, content, replyToId = null, extras) => {
      const s = get();
      const author = s.currentUserId ? s.users[s.currentUserId] : undefined;
      if (!author) return Promise.reject(new Error('Not signed in'));
      const nonce = newNonce();
      const pid = pendingId(nonce);
      const ch = s.channels[channelId];
      const optimistic: Message = {
        id: pid,
        channel_id: channelId,
        ...(ch?.guild_id ? { guild_id: ch.guild_id } : {}),
        author,
        content,
        timestamp: new Date().toISOString(),
        nonce,
        ...(replyToId ? { message_reference: { message_id: replyToId } } : {}),
        local: { status: 'sending', nonce },
      };
      // Sending while reading history goes back to the present, or the message would have nowhere
      // to appear.
      if (s.windows[channelId]?.atLatest === false) void get().jumpToPresent(channelId);
      set((st) => {
        // A channel never opened still has its history to read (`/msg`, a forward note).
        const w = st.windows[channelId] ?? { ...emptyWindow(), unloaded: true };
        return {
          messages: { ...st.messages, [pid]: optimistic },
          windows: { ...st.windows, [channelId]: { ...w, pending: [...w.pending, pid] } },
        };
      });
      return deliver(channelId, content, nonce, replyToId, extras);
    },

    retryMessage: (channelId, nonce) => {
      const m = get().messages[pendingId(nonce)];
      if (!m || m.local?.status !== 'failed') return Promise.reject(new Error('Nothing to retry'));
      // As for a first send: from the history the retried message would have nowhere to appear.
      if (get().windows[channelId]?.atLatest === false) void get().jumpToPresent(channelId);
      set((st) => ({
        messages: { ...st.messages, [m.id]: { ...m, local: { status: 'sending', nonce } } },
      }));
      return deliver(
        channelId,
        m.content,
        nonce,
        m.message_reference?.message_id ?? null,
        sentExtras.get(nonce),
      );
    },

    editMessage: async (channelId, messageId, content) => {
      const msg = await rest.editMessage(channelId, messageId, content);
      set((s) => putServerMessage(s, msg));
      return msg;
    },

    dismissLocalMessage: (channelId, messageId) => {
      set((s) => removeFromWindowState(s, channelId, messageId));
    },

    deleteMessage: async (channelId, messageId) => {
      const before = get().messages[messageId];
      const wasListed = get().windows[channelId]?.ids.includes(messageId) ?? false;
      set((s) => removeFromWindowState(s, channelId, messageId));
      try {
        await rest.deleteMessage(channelId, messageId);
      } catch (e) {
        // Put the one message back into the window as it is now (SEC-AUD-036): restoring the whole
        // earlier window would drop messages that arrived while the request was out.
        if (before)
          set((s) => {
            const cur = s.windows[channelId];
            return {
              messages: { ...s.messages, [messageId]: s.messages[messageId] ?? before },
              windows:
                cur && wasListed
                  ? { ...s.windows, [channelId]: { ...cur, ids: mergeIds(cur.ids, [messageId]) } }
                  : s.windows,
            };
          });
        throw e;
      }
    },

    pinMessage: async (channelId, messageId, pinned) => {
      const before = get().messages[messageId];
      if (!before) return;
      set((s) => ({ messages: { ...s.messages, [messageId]: { ...before, pinned } } }));
      try {
        if (pinned) await rest.pinMessage(channelId, messageId);
        else await rest.unpinMessage(channelId, messageId);
      } catch (e) {
        // Undo only the pin flag; edits and reactions that arrived meanwhile stay.
        set((s) => {
          const cur = s.messages[messageId];
          return cur
            ? { messages: { ...s.messages, [messageId]: { ...cur, pinned: before.pinned } } }
            : {};
        });
        throw e;
      }
    },

    votePoll: async (channelId, messageId, answerId, add) => {
      const before = get().messages[messageId];
      if (!before?.poll) return;
      set((s) => ({
        messages: { ...s.messages, [messageId]: withVote(before, answerId, add) },
      }));
      try {
        if (add) await rest.votePoll(channelId, messageId, answerId);
        else await rest.unvotePoll(channelId, messageId, answerId);
      } catch (e) {
        set((s) => {
          const cur = s.messages[messageId];
          return cur
            ? { messages: { ...s.messages, [messageId]: { ...cur, poll: before.poll } } }
            : {};
        });
        throw e;
      }
    },

    endPoll: async (channelId, messageId) => {
      await rest.endPoll(channelId, messageId);
    },

    forwardMessage: (targetChannelId, source) =>
      rest.forwardMessage(targetChannelId, source, newNonce()).then((msg) => {
        set((s) => putServerMessage(s, msg));
        return msg;
      }),

    markUnread: async (channelId, messageId) => {
      const ids = get().windows[channelId]?.ids ?? [];
      const at = ids.indexOf(messageId);
      // The loaded window may start at the message: step back one snowflake instead.
      const before =
        at > 0 ? ids[at - 1]! : /^\d+$/.test(messageId) ? (BigInt(messageId) - 1n).toString() : '0';
      heldAcks.add(channelId);
      // A read mark still waiting for its turn would undo this one.
      clearTimeout(ackTimers.get(channelId));
      ackTimers.delete(channelId);
      set((st) => ({
        readStates: {
          ...st.readStates,
          [channelId]: { channel_id: channelId, last_message_id: before, mention_count: 0 },
        },
      }));
      await rest.markMessageUnread(channelId, before);
      return before;
    },

    releaseAck: (channelId) => {
      heldAcks.delete(channelId);
    },

    ackChannel: (channelId) => {
      if (heldAcks.has(channelId)) return;
      const onScreen = get().windows[channelId]?.ids.at(-1);
      if (!onScreen) return;
      queuedAcks.set(channelId, onScreen);
      const fire = () => {
        ackTimers.delete(channelId);
        if (heldAcks.has(channelId)) return;
        lastAckAt.set(channelId, Date.now());
        const s = get();
        const newest = queuedAcks.get(channelId);
        const read = s.readStates[channelId]?.last_message_id ?? null;
        if (!newest || (read && cmpId(read, newest) >= 0)) return;
        set((st) => ({
          readStates: {
            ...st.readStates,
            [channelId]: { channel_id: channelId, last_message_id: newest, mention_count: 0 },
          },
        }));
        rest.ackMessage(channelId, newest).catch(() => {
          /* read state is re-sent on the next view; a failed ack is not user-visible */
        });
      };
      const wait = (lastAckAt.get(channelId) ?? 0) + ACK_THROTTLE_MS - Date.now();
      if (wait <= 0) fire();
      else if (!ackTimers.has(channelId)) ackTimers.set(channelId, setTimeout(fire, wait));
    },

    markChannelsRead: (channelIds) => {
      const s = get();
      const readStates = { ...s.readStates };
      const marks: { channel_id: string; message_id: string }[] = [];
      for (const channelId of channelIds) {
        heldAcks.delete(channelId);
        clearTimeout(ackTimers.get(channelId));
        ackTimers.delete(channelId);
        const newest = newestKnown(s, channelId);
        if (!newest) continue;
        const read = readStates[channelId];
        if (read?.last_message_id && cmpId(read.last_message_id, newest) >= 0) {
          if (!read.mention_count) continue;
        }
        readStates[channelId] = {
          channel_id: channelId,
          last_message_id: newest,
          mention_count: 0,
        };
        marks.push({ channel_id: channelId, message_id: newest });
      }
      if (!marks.length) return;
      set({ readStates });
      // A failed ack is not user-visible: the server's read state comes back with the next session.
      const one = (m: { channel_id: string; message_id: string }) =>
        rest.ackMessage(m.channel_id, m.message_id).catch(() => undefined);
      if (marks.length === 1) {
        void one(marks[0]!);
        return;
      }
      for (let i = 0; i < marks.length; i += rest.ACK_BULK_MAX) {
        const chunk = marks.slice(i, i + rest.ACK_BULK_MAX);
        // One channel the viewer lost access to fails the whole request: then one by one.
        rest.ackBulk(chunk).catch(() => chunk.forEach((m) => void one(m)));
      }
    },

    markGuildRead: (guildId) => {
      const s = get();
      const readStates = { ...s.readStates };
      for (const c of Object.values(s.channels)) {
        if (c.guild_id !== guildId || c.type === 4) continue;
        heldAcks.delete(c.id);
        clearTimeout(ackTimers.get(c.id));
        ackTimers.delete(c.id);
        const newest = newestKnown(s, c.id);
        if (newest)
          readStates[c.id] = { channel_id: c.id, last_message_id: newest, mention_count: 0 };
      }
      set({ readStates });
      rest.ackGuild(guildId).catch(() => undefined);
    },

    toggleReaction: async (channelId, messageId, emoji) => {
      const before = get().messages[messageId];
      if (!before) return;
      const mine = before.reactions?.some((r) => r.me && reactionKey(r) === emoji) ?? false;
      set((s) => ({
        messages: { ...s.messages, [messageId]: withReaction(before, emoji, !mine) },
      }));
      try {
        if (mine) await rest.removeReaction(channelId, messageId, emoji);
        else await rest.addReaction(channelId, messageId, emoji);
      } catch (e) {
        // Undo the reactions on the message as it is now (edits stay), then let the caller tell the member.
        set((s) => {
          const cur = s.messages[messageId];
          return cur
            ? { messages: { ...s.messages, [messageId]: { ...cur, reactions: before.reactions } } }
            : {};
        });
        throw e;
      }
    },

    createGuild: async (name, template, icon) => {
      const guild = await rest.createGuild(name, template, icon);
      get().applyDispatch('GUILD_CREATE', guild);
      return guild;
    },

    acceptInvite: async (code) => {
      const invite = await rest.acceptInvite(code);
      // The gateway also delivers GUILD_CREATE; loading here makes the guild usable immediately.
      // A group DM invite has no guild: the gateway delivers the new DM channel.
      if (invite.type !== 1 && invite.guild)
        await get()
          .loadGuild(invite.guild.id)
          .catch(() => undefined);
      return invite;
    },

    createChannel: async (guildId, body) => {
      const channel = await rest.createChannel(guildId, body);
      get().applyDispatch('CHANNEL_CREATE', { ...channel, guild_id: channel.guild_id ?? guildId });
      return channel;
    },

    loadAroundMessage: async (channelId, messageId) => {
      const w = get().windows[channelId];
      if (w?.ids.includes(messageId)) return;
      newWindowFetch(channelId);
      jumpingTo.set(channelId, messageId);
      patchWindow(channelId, { loading: true, error: null, buffer: undefined });
      const wanted = stillWanted(channelId);
      try {
        const list = await rest.fetchMessagesAround(channelId, messageId);
        if (!wanted()) return;
        jumpingTo.delete(channelId);
        set((s) => ({
          ...ingest(s, list),
          windows: {
            ...s.windows,
            [channelId]: {
              ...emptyWindow(),
              pending: s.windows[channelId]?.pending ?? [],
              ids: list.map((m) => m.id),
              hasMoreBefore: list.length > 0,
              atLatest: false,
              fetchedAt: Date.now(),
            },
          },
        }));
      } catch (e) {
        if (!wanted()) return;
        jumpingTo.delete(channelId);
        patchWindow(channelId, {
          loading: false,
          error: e instanceof Error ? e.message : 'Failed to load messages',
        });
      }
    },

    jumpToPresent: async (channelId) => {
      readingAt.delete(channelId);
      jumpingTo.delete(channelId);
      // Unsent messages stay: only the history is replaced.
      set((s) => ({
        windows: {
          ...s.windows,
          [channelId]: {
            ...emptyWindow(),
            pending: s.windows[channelId]?.pending ?? [],
            unloaded: true,
          },
        },
      }));
      await get().loadInitialMessages(channelId);
    },

    discardMessage: (channelId, nonce) =>
      set((s) => {
        const pid = pendingId(nonce);
        const messages = { ...s.messages };
        delete messages[pid];
        const w = s.windows[channelId];
        return {
          messages,
          ...(w
            ? {
                windows: {
                  ...s.windows,
                  [channelId]: { ...w, pending: w.pending.filter((p) => p !== pid) },
                },
              }
            : {}),
        };
      }),
  };
});

export function resetStore(): void {
  for (const t of ackTimers.values()) clearTimeout(t);
  ackTimers.clear();
  lastAckAt.clear();
  heldAcks.clear();
  queuedAcks.clear();
  jumpingTo.clear();
  windowFetch.clear();
  readingAt.clear();
  useStore.setState({ ...emptyData(), connection: 'idle' });
}
