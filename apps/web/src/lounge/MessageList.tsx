import {
  observeElementRect,
  useVirtualizer,
  type Rect,
  type Virtualizer,
} from '@tanstack/react-virtual';
import { useRovingTabindex } from '../a11y/useRovingTabindex';
import { hasKeyword, useKeywordMatcher } from './keywords';
import { CustomEmoji } from './msg/CustomEmoji';
import type { Resolvers } from '@sideroom/markdown-react';
import { Icon } from '@sideroom/ui';
import {
  useCallback,
  useContext,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from 'react';
import {
  useChannels,
  useCurrentUser,
  useGuild,
  useLoungeActions,
  useMembers,
  useMessages,
  useRoles,
  useUsers,
  LoungeDataContext,
  type Message,
  type Snowflake,
} from './data';
import { announce } from '../a11y/announcer';
import { useT } from '../i18n';
import { MessageItem, type NameDecor, type ReplyState } from './MessageItem';
import { ConfirmAction } from './shell/ConfirmAction';
import { DeleteMessageDialog, ForwardDialog, PinMessageDialog } from './msg/MessageDialogs';
import { ReactorsModal } from './msg/Reactors';
import { useStore } from '../store';
import { jumpingTo, readingAt } from '../store/reading';
import { cmpId } from '../store/reducer';
import { buildRows, estimateRow, grewAtEnd } from './messageRows';
import { openProfilePopout } from './profile/popoutStore';
import { bridgedColor, findBridgedMember, useBridgedMembers } from './bridge/members';
import { DmWelcome } from './shell/DmWelcome';
import { useHiddenAuthors } from './shell/hiddenAuthors';
import { toSaved, useSaved } from './shell/savedMessages';
import { useLoungeUi } from './store';
import { useLoungeGoto, useLoungeGotoMessage, useLoungeGotoThread, useLoungeRoute } from './nav';
import { formatDividerDate } from './time';
import { richCardResolvers } from './msg/RichCards';
import { failWith } from './actionError';
import { ChatPaneShown, usePageVisible } from './watched';
import './msg/msg.css';
import './msg/markdown.css';

/** Reports `fallback` while the scroll element has no layout (jsdom, first paint) so rows still render. */
const FALLBACK: Rect = { width: 600, height: 800 };
const observeRect = <T extends Element>(
  instance: Virtualizer<T, Element>,
  cb: (rect: Rect) => void,
) => observeElementRect(instance, (rect) => cb(rect.height === 0 ? FALLBACK : rect));

/** Reads text aloud with the browser's speech synthesis, when it has one. */
function speak(text: string) {
  if (typeof speechSynthesis === 'undefined') return;
  speechSynthesis.speak(new SpeechSynthesisUtterance(text));
}

const NEAR_BOTTOM = 80;
/** How long an opened channel keeps its newest message in view while rows are measured and media loads. */
const SETTLE_MS = 2500;
/** Scroll offset of channels the viewer left while reading history (restored when they come back). */
const savedScroll = new Map<string, number>();
const NEAR_TOP = 240;
/** How long after a jump to a linked message the list looks where it ended up. */
const LINK_CHECK_MS = 120;

export interface MessageListProps {
  channelId: Snowflake;
  /** Undefined for DMs. */
  guildId?: Snowflake | undefined;
  /** Shown in the welcome header and the accessible name. */
  title: string;
  isDm?: boolean;
  lastReadId?: Snowflake | null | undefined;
  onReply: (m: Message) => void;
  onEdit: (m: Message) => void;
  /** Message being edited in place, if any. */
  editingId?: Snowflake | null | undefined;
  onCancelEdit?: (() => void) | undefined;
  /** This list is a thread: no nested threads. */
  inThread?: boolean | undefined;
}

export function MessageList({
  channelId,
  guildId,
  title,
  isDm,
  lastReadId,
  onReply,
  onEdit,
  editingId,
  onCancelEdit,
  inThread,
}: MessageListProps) {
  const t = useT();
  const { messageId: targetId } = useLoungeRoute();
  // A page asked for on behalf of a link the address no longer names must not pull a later reload there.
  // Declared before useMessages: its load effect reads this.
  useEffect(() => {
    if (jumpingTo.get(channelId) !== targetId) jumpingTo.delete(channelId);
  }, [channelId, targetId]);
  const { messages, hasMore, loadingOlder, atLatest, error } = useMessages(channelId);
  // A failed first load is not an empty channel (SEC-AUD-036): no "start of #channel", an error and Retry.
  const loadFailed = !!error && messages.length === 0;
  const me = useCurrentUser();
  const users = useUsers();
  const members = useMembers(guildId);
  const roles = useRoles(guildId);
  const channels = useChannels(guildId);
  const actions = useLoungeActions();
  const goto = useLoungeGoto();
  const gotoThread = useLoungeGotoThread();
  const gotoMessage = useLoungeGotoMessage();
  const openDialog = useLoungeUi((s) => s.openDialog);
  const bookmarks = useSaved((s) => s.bookmarks);
  const guild = useGuild(guildId);
  // Channel-level bits (overwrites applied) win over the guild-level fallback (D-178).
  const chanPerms = channels.find((c) => c.id === channelId)?.permissions;
  const canManage = chanPerms ? chanPerms.manageMessages : !!guild?.permissions.manageMessages;
  const canPin = chanPerms ? chanPerms.pinMessages : guild ? !!guild.permissions.pinMessages : true;
  const canEditChannel =
    !!guildId && !inThread && (chanPerms?.manageChannels ?? !!guild?.permissions.manageChannels);
  const [deleting, setDeleting] = useState<Message | null>(null);
  const [pinning, setPinning] = useState<Message | null>(null);
  const [forwarding, setForwarding] = useState<Message | null>(null);
  const [reactors, setReactors] = useState<{ m: Message; emoji?: string } | null>(null);
  const myRoleIds = useMemo(
    () => members.find((mem) => mem.user.id === me.id)?.roleIds ?? [],
    [members, me.id],
  );

  const canThread =
    !!guildId && !inThread && (chanPerms ? chanPerms.createThreads !== false : true);
  // Mark Unread moves the NEW divider before the chosen message without leaving the channel.
  const [unreadFrom, setUnreadFrom] = useState<Snowflake | null>(null);
  const hidden = useHiddenAuthors();
  const [shownRuns, setShownRuns] = useState<ReadonlySet<string>>(() => new Set());
  const rows = useMemo(
    () =>
      buildRows(messages, {
        lastReadId: unreadFrom ?? lastReadId,
        atStart: !hasMore && !loadFailed,
        // Mark Unread is the viewer's own choice, so its divider shows even above their own message.
        ...(unreadFrom ? {} : { selfId: me.id }),
        hidden,
        revealed: shownRuns,
      }),
    [messages, lastReadId, unreadFrom, hasMore, loadFailed, me.id, hidden, shownRuns],
  );

  const byId = useMemo(() => new Map(messages.map((m) => [m.id, m])), [messages]);
  // Name colour of each member's highest coloured role, plus that role's gradient and icon (LNG-MSGUI-002).
  const roleDecor = useMemo(() => {
    const out = new Map<Snowflake, NameDecor>();
    const byRole = new Map(roles.map((r) => [r.id, r]));
    for (const mem of members) {
      const best = mem.roleIds
        .map((id) => byRole.get(id))
        .filter((r): r is NonNullable<typeof r> => !!r && !!r.color)
        .sort((a, b) => b.position - a.position)[0];
      const iconRole = mem.roleIds
        .map((id) => byRole.get(id))
        .filter((r): r is NonNullable<typeof r> => !!r && !!r.emoji)
        .sort((a, b) => b.position - a.position)[0];
      if (best?.color || iconRole)
        out.set(mem.user.id, {
          ...(best?.color ? { color: best.color } : {}),
          ...(best?.colorSecondary ? { secondary: best.colorSecondary } : {}),
          ...(best?.colorSecondary && best.colorTertiary ? { tertiary: best.colorTertiary } : {}),
          ...(iconRole?.emoji ? { icon: iconRole.emoji, iconName: iconRole.name } : {}),
        });
    }
    return out;
  }, [members, roles]);
  const roleColor = useMemo(() => {
    const out = new Map<Snowflake, string>();
    for (const [id, d] of roleDecor) if (d.color) out.set(id, d.color);
    return out;
  }, [roleDecor]);

  // Re-resolve mentions when the Discord members of a server arrive.
  const bridgedLoaded = useBridgedMembers((s) => s.byGuild);
  const resolvers: Resolvers = useMemo(
    () => ({
      user: (id) => {
        const u = users[id];
        // A Discord member of a bridged server reads like any other mention (owner direction). This server's
        // bridged members are looked at first, so a colliding id is the Discord member, never an account here.
        const b = guildId ? findBridgedMember(id, guildId) : u ? undefined : findBridgedMember(id);
        if (b)
          return {
            name: b.display_name,
            ...(bridgedColor(b) ? { color: bridgedColor(b)! } : {}),
          };
        return u
          ? { name: u.displayName, ...(roleColor.get(id) ? { color: roleColor.get(id)! } : {}) }
          : undefined;
      },
      role: (id) => {
        const r = roles.find((x) => x.id === id);
        return r ? { name: r.name, ...(r.color ? { color: r.color } : {}) } : undefined;
      },
      channel: (id) => {
        const c = channels.find((x) => x.id === id);
        return c ? { name: c.name } : undefined;
      },
      ...richCardResolvers,
      customEmoji: (e) => <CustomEmoji id={e.id} name={e.name} animated={e.animated} />,
    }),
    // eslint-disable-next-line react-hooks/exhaustive-deps -- re-resolve when the Discord members arrive
    [users, roles, channels, roleColor, bridgedLoaded, guildId],
  );

  const scroller = useRef<HTMLDivElement | null>(null);
  // Messages are one Tab stop with Up/Down/Home/End between them (a11y/useRovingTabindex.ts); their own buttons stay tabbable.
  useRovingTabindex(scroller, { selector: '.lng-msg' });
  const v = useVirtualizer({
    count: rows.length,
    getScrollElement: () => scroller.current,
    estimateSize: (i) => estimateRow(rows[i]!),
    getItemKey: (i) => rows[i]?.key ?? i,
    overscan: 8,
    initialRect: FALLBACK,
    observeElementRect: observeRect,
  });

  const [bannerDismissed, setBannerDismissed] = useState(false);
  const unreadCount = useMemo(() => {
    const from = unreadFrom ?? lastReadId;
    const idx = from ? messages.findIndex((m) => m.id === from) : -1;
    return idx < 0 ? 0 : messages.slice(idx + 1).filter((m) => m.author.id !== me.id).length;
  }, [messages, lastReadId, unreadFrom, me.id]);
  // First unread message and first unread mention for the floating jump pills (LNG-CHN-012).
  const { firstUnreadId, mentionIds } = useMemo(() => {
    const from = unreadFrom ?? lastReadId;
    const idx = from ? messages.findIndex((m) => m.id === from) : -1;
    const after = idx < 0 ? [] : messages.slice(idx + 1).filter((m) => m.author.id !== me.id);
    const ids = after
      .filter(
        (m) =>
          !!m.mentionIds?.includes(me.id) ||
          !!m.mentionEveryone ||
          !!m.mentionRoleIds?.some((r) => myRoleIds.includes(r)),
      )
      .map((m) => m.id);
    return { firstUnreadId: after[0]?.id, mentionIds: ids };
  }, [messages, lastReadId, unreadFrom, me.id, myRoleIds]);
  const [atBottom, setAtBottom] = useState(true);
  const atBottomRef = useRef(true);
  const lastKey = rows[rows.length - 1]?.key;
  const lastMsg = messages[messages.length - 1];
  // A jumped-to window is not at the newest message: appended pages must not drag the view to the end.
  const wasLatest = useRef(atLatest ?? true);

  const scrollToEnd = useCallback(() => {
    if (rows.length) v.scrollToIndex(rows.length - 1, { align: 'end' });
  }, [v, rows.length]);

  // Opening a channel (or switching) jumps to the newest message.
  const settleUntil = useRef(0);
  // The message the address points at, kept in the middle while the list settles.
  const jumpHold = useRef<{ key: string; until: number } | null>(null);
  const mountedChannel = useRef<Snowflake | null>(null);
  useLayoutEffect(() => {
    if (mountedChannel.current === channelId) return;
    mountedChannel.current = channelId;
    const saved = savedScroll.get(channelId);
    if (saved !== undefined && !targetId) {
      atBottomRef.current = false;
      setAtBottom(false);
      v.scrollToOffset(saved);
      return;
    }
    // A linked message may be anywhere: nothing counts as seen until the view has been measured.
    atBottomRef.current = !targetId;
    setAtBottom(!targetId);
    settleUntil.current = performance.now() + SETTLE_MS;
    scrollToEnd();
  }, [channelId, scrollToEnd, v, targetId]);

  // XC-VIS-001: rows are measured, and pictures and embeds load, after that first jump. The list grew under the
  // reader and a channel with attachments opened on "You're viewing older messages". While the opening settles
  // (or while the reader is at the bottom) a change of the total height keeps the newest message in view; any
  // wheel, touch or key from the reader ends the settling.
  const totalSize = v.getTotalSize();
  useLayoutEffect(() => {
    if (targetId || !wasLatest.current) return;
    if (atBottomRef.current || performance.now() < settleUntil.current) scrollToEnd();
  }, [totalSize, scrollToEnd, targetId]);
  const stopSettling = useCallback(() => {
    settleUntil.current = 0;
    if (jumpHold.current) jumpHold.current.until = 0;
  }, []);
  useEffect(() => {
    const el = scroller.current;
    return () => {
      if (!el) return;
      const away = el.scrollHeight - el.scrollTop - el.clientHeight >= NEAR_BOTTOM;
      if (away) savedScroll.set(channelId, el.scrollTop);
      else savedScroll.delete(channelId);
    };
  }, [channelId]);

  // New message at the end: follow if the viewer is at the bottom, or it is their own. Sending always
  // brings the view to the end, also out of the history or away from a linked message.
  const prevLast = useRef<string | undefined>(undefined);
  useLayoutEffect(() => {
    if (prevLast.current !== undefined && prevLast.current !== lastKey) {
      const own = lastMsg?.author.id === me.id;
      const ownArrived = own && grewAtEnd(rows, prevLast.current);
      if (own && lastMsg?.pending) {
        atBottomRef.current = true;
        setAtBottom(true);
        readingAt.delete(channelId);
        // A linked message must not pull the view back.
        jumpHold.current = targetId ? { key: `${channelId}:${targetId}`, until: 0 } : null;
        settleUntil.current = performance.now() + SETTLE_MS;
        scrollToEnd();
        if (targetId && !inThread) goto(guildId ?? '@me', channelId);
      } else if (wasLatest.current && (atBottomRef.current || ownArrived)) {
        scrollToEnd();
      }
    }
    prevLast.current = lastKey;
    wasLatest.current = atLatest ?? true;
  }, [
    lastKey,
    rows,
    lastMsg,
    me.id,
    scrollToEnd,
    atLatest,
    channelId,
    guildId,
    targetId,
    inThread,
    goto,
  ]);

  // The last message the server has: unsent and failed rows stay below it and do not count.
  const lastSent = messages.findLast((m) => !m.pending && !m.failed);

  // Screen readers hear a new message from someone else in the open channel (XC-A11Y-002) without focus
  // moving. Loading history or opening a channel changes the last row too, so only a newly arrived id counts.
  const announced = useRef<{ channel: Snowflake; id: string | undefined } | null>(null);
  useEffect(() => {
    const prev = announced.current;
    announced.current = { channel: channelId, id: lastSent?.id };
    if (!prev || prev.channel !== channelId || !lastSent || prev.id === lastSent.id) return;
    if (lastSent.author.id === me.id) return;
    if (!prev.id || cmpId(lastSent.id, prev.id) <= 0) return;
    const author = lastSent.author.displayName;
    const text = lastSent.content.trim();
    announce(
      text
        ? t('a11y.announce.messageFrom', { author, text: text.slice(0, 200) })
        : t('a11y.announce.messageFromAttachment', { author }),
    );
  }, [channelId, lastSent, me.id, t]);

  // History prepended (Q170): keep the reader's place by the measured growth of the scroll height. The
  // recorded height is taken at the end of every commit, so the next prepend sees the pre-prepend height.
  // scrollToIndex on the previously first message is the fallback when no height was recorded. When the
  // previously first message is gone (the window was fetched again), the message the reader was on is
  // put back where it was.
  const firstId = messages[0]?.id;
  const lastSentId = lastSent?.id;
  const prevFirst = useRef<{
    channel: Snowflake;
    id: string | undefined;
    last: string | undefined;
  }>({
    channel: channelId,
    id: firstId,
    last: lastSentId,
  });
  const prevHeight = useRef(0);
  const anchor = useRef<{ id: Snowflake; delta: number } | null>(null);
  useLayoutEffect(() => {
    const el = scroller.current;
    const p = prevFirst.current;
    if (p.channel === channelId && p.id && firstId && p.id !== firstId && el) {
      const growth = el.scrollHeight - prevHeight.current;
      const at = anchor.current;
      // With both ends of what was loaded still there, the change was only put in front. Otherwise the
      // window was fetched again, and its height says nothing about the reader's place.
      if (!byId.has(p.id) || (p.last !== undefined && !byId.has(p.last))) {
        if (at && !atBottomRef.current) {
          const idx = rows.findIndex((r) => r.kind === 'message' && r.message.id === at.id);
          const offset = idx < 0 ? undefined : v.getOffsetForIndex(idx, 'start');
          if (offset) el.scrollTop = offset[0] - at.delta;
        }
      } else if (prevHeight.current > 0 && growth > 0) {
        el.scrollTop += growth;
      } else {
        const idx = rows.findIndex((r) => r.kind === 'message' && r.message.id === p.id);
        if (idx > 0) v.scrollToIndex(idx, { align: 'start' });
      }
    }
    prevFirst.current = { channel: channelId, id: firstId, last: lastSentId };
    prevHeight.current = el?.scrollHeight ?? 0;
  }, [firstId, lastSentId, channelId, rows, byId, v]);

  const loadedCount = messages.length;
  const hasTarget = !!targetId && byId.has(targetId);
  const revealed = useRef<string | null>(null);
  /** The linked message is not loaded yet and its page has not been asked for and answered. */
  const linkPending = useCallback(
    () =>
      !!targetId && !hasTarget && (revealed.current !== `${channelId}:${targetId}` || loadingOlder),
    [channelId, targetId, hasTarget, loadingOlder],
  );

  // Read state (Q128): the newest message is on screen when the viewer is at the bottom of the live window,
  // with the tab in front and, on a phone, the chat pane shown. Store-side, acks are throttled to one per
  // second per channel. This is not "Mark as read": it covers only what is loaded and keeps a Mark Unread.
  // Only whether it is there: the mock data is a new object after every action, marking read included.
  const mock = useContext(LoungeDataContext) !== null;
  const pageVisible = usePageVisible();
  const paneShown = useContext(ChatPaneShown);
  const ackId = lastSent && (atLatest ?? true) ? lastSent.id : undefined;
  useEffect(() => {
    // The ref too: on the first commit the state has not caught up with a link or a saved place.
    if (!atBottom || !atBottomRef.current || !ackId || !pageVisible || !paneShown) return;
    // The newest page under a linked message still being fetched is not being read.
    if (linkPending()) return;
    if (mock) actions.markRead(channelId);
    else useStore.getState().ackChannel(channelId);
  }, [actions, atBottom, ackId, channelId, pageVisible, paneShown, mock, linkPending]);

  // Where a link ended up is known only once it has been scrolled to, and a channel too short to scroll
  // sends no scroll event.
  useEffect(() => {
    if (!targetId || loadedCount === 0 || loadingOlder || linkPending()) return;
    const timer = setTimeout(() => {
      const el = scroller.current;
      if (!el) return;
      const near = el.scrollHeight - el.scrollTop - el.clientHeight < NEAR_BOTTOM;
      atBottomRef.current = near;
      setAtBottom(near);
    }, LINK_CHECK_MS);
    return () => clearTimeout(timer);
  }, [targetId, loadedCount, loadingOlder, totalSize, linkPending]);

  const onScroll = useCallback(() => {
    const el = scroller.current;
    if (!el) return;
    const near = el.scrollHeight - el.scrollTop - el.clientHeight < NEAR_BOTTOM;
    atBottomRef.current = near;
    setAtBottom((prev) => (prev === near ? prev : near));
    // Which message the reader is on, so that nothing takes it away from them.
    if (near && (atLatest ?? true)) {
      anchor.current = null;
      readingAt.delete(channelId);
    } else {
      const item = v
        .getVirtualItems()
        .find((i) => i.end > el.scrollTop && rows[i.index]?.kind === 'message');
      const row = item && rows[item.index];
      if (item && row?.kind === 'message') {
        anchor.current = { id: row.message.id, delta: item.start - el.scrollTop };
        readingAt.set(channelId, row.message.id);
      }
    }
    if (el.scrollTop < NEAR_TOP && hasMore && !loadingOlder) actions.loadOlder(channelId);
    // Viewing a jumped-to window: reaching the bottom loads the next page (LNG-MSGUI-001).
    if (near && atLatest === false && !loadingOlder) actions.loadNewer?.(channelId);
  }, [actions, channelId, hasMore, loadingOlder, atLatest, rows, v]);

  // Short channels never scroll, so onScroll never asks for more history.
  useEffect(() => {
    const el = scroller.current;
    if (el && el.clientHeight > 0 && el.scrollHeight <= el.clientHeight && hasMore && !loadingOlder)
      actions.loadOlder(channelId);
  }, [actions, channelId, hasMore, loadingOlder, messages.length]);

  const flash = useCallback((id: Snowflake) => {
    // A slow render may not have drawn the row yet: look a few more times.
    const attempt = (left: number) => {
      setTimeout(() => {
        const el = scroller.current?.querySelector(`[data-message-id="${id}"]`);
        if (!el) {
          if (left > 0) attempt(left - 1);
          return;
        }
        el.setAttribute('data-flash', '');
        setTimeout(() => el.removeAttribute('data-flash'), 2000);
      }, 120);
    };
    attempt(10);
  }, []);

  // A reply preview or pin notice pointing outside the loaded window: load around it, then scroll.
  const [wanted, setWanted] = useState<Snowflake | null>(null);
  const jumpTo = useCallback(
    (id: Snowflake) => {
      stopSettling();
      const idx = rows.findIndex((r) => r.kind === 'message' && r.message.id === id);
      if (idx >= 0) {
        v.scrollToIndex(idx, { align: 'center' });
        flash(id);
      } else if (actions.revealMessage) {
        setWanted(id);
        actions.revealMessage(channelId, id);
      }
    },
    [rows, v, flash, actions, channelId, stopSettling],
  );
  useEffect(() => {
    if (!wanted || !byId.has(wanted)) return;
    const idx = rows.findIndex((r) => r.kind === 'message' && r.message.id === wanted);
    if (idx < 0) return;
    setWanted(null);
    v.scrollToIndex(idx, { align: 'center' });
    flash(wanted);
  }, [wanted, byId, rows, v, flash]);

  // /channels/:guild/:channel/:message (search "jump"): load the page around it if needed, scroll to it
  // and flash it. The scroll is held while the list settles, not done once: rows are measured and
  // pictures load afterwards, and an effect re-run (React's development double mount) resets the list to
  // the top of the channel.
  useEffect(() => {
    if (!targetId) {
      revealed.current = null; // followed again, the link is fetched again
      return;
    }
    // Once the message has been here, a window fetched again around another place is not pulled back.
    if (hasTarget) revealed.current = `${channelId}:${targetId}`;
    if (hasTarget || loadedCount === 0 || loadingOlder) return;
    if (revealed.current === `${channelId}:${targetId}`) return; // once; a deleted message stays absent
    revealed.current = `${channelId}:${targetId}`;
    actions.revealMessage?.(channelId, targetId);
  }, [actions, channelId, targetId, hasTarget, loadedCount, loadingOlder]);
  const flashed = useRef<string | null>(null);
  useLayoutEffect(() => {
    if (!targetId || !hasTarget) return;
    const key = `${channelId}:${targetId}`;
    if (jumpHold.current?.key !== key)
      jumpHold.current = { key, until: performance.now() + SETTLE_MS };
    else if (performance.now() >= jumpHold.current.until) return;
    const idx = rows.findIndex((r) => r.kind === 'message' && r.message.id === targetId);
    if (idx < 0) return;
    v.scrollToIndex(idx, { align: 'center' });
    if (flashed.current === key) return;
    flashed.current = key;
    flash(targetId);
  }, [channelId, targetId, hasTarget, rows, totalSize, v, flash]);

  /** The viewer is going back to the newest messages: nothing may hold them where they were. */
  const followPresent = useCallback(() => {
    anchor.current = null;
    atBottomRef.current = true;
    setAtBottom(true);
    jumpHold.current = null;
    flashed.current = null;
  }, []);

  const onMention = useCallback(
    (t: { kind: 'user' | 'role' | 'channel'; id: Snowflake }) => {
      if (t.kind === 'channel' && guildId) goto(guildId, t.id);
      // The mention that was just clicked still has focus: the popout opens next to it.
      else if (t.kind === 'user')
        openProfilePopout(
          { userId: t.id, guildId },
          document.activeElement instanceof HTMLElement ? document.activeElement : null,
        );
    },
    [goto, guildId],
  );
  const onOpenProfile = useCallback(
    (userId: Snowflake, anchor: HTMLElement) => openProfilePopout({ userId, guildId }, anchor),
    [guildId],
  );
  const onReact = useCallback(
    (m: Message, e: string) => actions.toggleReaction(m.channelId, m.id, e),
    [actions],
  );
  const onDelete = useCallback(
    (m: Message, skipConfirm: boolean) => {
      if (skipConfirm) actions.deleteMessage?.(m.channelId, m.id);
      else setDeleting(m);
    },
    [actions],
  );
  const onPin = useCallback((m: Message) => setPinning(m), []);
  const onForward = useCallback((m: Message) => setForwarding(m), []);
  const onViewReactions = useCallback((m: Message, emoji?: string) => {
    setReactors(emoji ? { m, emoji } : { m });
  }, []);
  // The editor closes only once the save went through; a failed save keeps it open with the typed text (SEC-AUD-135).
  const editingRef = useRef(editingId);
  editingRef.current = editingId;
  const onSaveEdit = useCallback(
    async (m: Message, content: string): Promise<boolean> => {
      const saved = await actions.editMessage(m.channelId, m.id, content);
      // Escape (or another edit) while the save was out: do not close an editor that is no longer this one.
      if (saved && editingRef.current === m.id) onCancelEdit?.();
      return saved;
    },
    [actions, onCancelEdit],
  );
  const onVote = useCallback(
    (m: Message, answerId: number, add: boolean) =>
      actions.votePoll?.(m.channelId, m.id, answerId, add),
    [actions],
  );
  // SEC-AUD-147 (D-638): End Poll asks first.
  const [endingPoll, setEndingPoll] = useState<Message | null>(null);
  const onEndPoll = useCallback((m: Message) => setEndingPoll(m), []);
  const onRetry = useCallback(
    (m: Message) => {
      // Retried from the history, the list goes to the present, away from a linked message too.
      if (atLatest === false) {
        stopSettling();
        followPresent();
        if (targetId && !inThread) goto(guildId ?? '@me', channelId);
      }
      actions.retryMessage?.(m.channelId, m.id);
    },
    [actions, atLatest, stopSettling, followPresent, targetId, inThread, goto, guildId, channelId],
  );
  const onDiscard = useCallback(
    (m: Message) => actions.discardMessage?.(m.channelId, m.id),
    [actions],
  );

  const onMarkUnread = useCallback(
    (m: Message) => {
      void actions.markUnread?.(m.channelId, m.id).then((before) => {
        setUnreadFrom(before);
        setBannerDismissed(false);
      });
    },
    [actions],
  );
  const onBookmark = useCallback(
    (m: Message) => void useSaved.getState().toggleBookmark(toSaved(m, guildId)),
    [guildId],
  );
  const onRemind = useCallback(
    (m: Message, ms: number) =>
      void useSaved
        .getState()
        .addReminder({ note: '', remindAt: new Date(Date.now() + ms), ref: toSaved(m, guildId) })
        .catch(failWith('lounge.actionError.remind')),
    [guildId],
  );
  const onCreateThread = useCallback(
    (m: Message) => {
      if (guildId)
        openDialog({ kind: 'createThread', guildId, channelId: m.channelId, messageId: m.id });
    },
    [guildId, openDialog],
  );
  const onOpenThread = useCallback(
    (m: Message, threadId: Snowflake) => {
      if (guildId) gotoThread(guildId, m.channelId, threadId);
    },
    [guildId, gotoThread],
  );
  // Leaving a channel lets automatic read acks resume (Mark Unread holds them while it is open).
  useEffect(
    () => () => {
      actions.releaseUnread?.(channelId);
    },
    [actions, channelId],
  );
  // /tts messages from other people are read aloud as they arrive in the open channel.
  const spoken = useRef<string | null>(lastSent?.id ?? null);
  useEffect(() => {
    if (!lastSent || spoken.current === lastSent.id) return;
    spoken.current = lastSent.id;
    if (lastSent.tts && lastSent.author.id !== me.id)
      speak(
        t('lounge.messageList.speechText', {
          name: lastSent.author.displayName,
          content: lastSent.content,
        }),
      );
  }, [lastSent, me.id, t]);

  const oldestId = messages[0]?.id;
  const replyState = (m: Message): ReplyState => {
    if (!m.replyToId) return 'loaded';
    if (byId.has(m.replyToId)) return 'loaded';
    // Inside the loaded range but absent: the original was deleted.
    return oldestId && cmpId(m.replyToId, oldestId) > 0 ? 'deleted' : 'unloaded';
  };
  const keywordRe = useKeywordMatcher();
  const mentionsMe = (m: Message) =>
    m.author.id !== me.id &&
    (!!m.mentionIds?.includes(me.id) ||
      hasKeyword(keywordRe, m.content) ||
      !!m.mentionEveryone ||
      !!m.mentionRoleIds?.some((r) => myRoleIds.includes(r)));

  return (
    // SEC-AUD-168 (D-648): a direct message's list starts blacked out in a bug report's screenshot.
    <div className="lng-messages-wrap" data-sr-private={isDm ? '' : undefined}>
      {unreadCount > 0 && !bannerDismissed && !atBottom && (
        <div className="lng-unread-banner" role="status">
          <button
            type="button"
            className="lng-unread-jump"
            onClick={() => firstUnreadId && jumpTo(firstUnreadId)}
          >
            {t('lounge.messageList.newMessages', {
              count: unreadCount >= 50 ? '50+' : unreadCount,
              n: unreadCount,
            })}
          </button>
          <button
            type="button"
            onClick={() => {
              actions.releaseUnread?.(channelId);
              setUnreadFrom(null);
              actions.markRead(channelId);
              setBannerDismissed(true);
            }}
          >
            {t('lounge.messageList.markAsRead')}
          </button>
        </div>
      )}
      {mentionIds.length > 0 && !bannerDismissed && (
        <button
          type="button"
          className="lng-jump-pill"
          data-edge="top"
          style={{ insetBlockStart: unreadCount > 0 && !atBottom ? 40 : 8 }}
          onClick={() => mentionIds[0] && jumpTo(mentionIds[0])}
        >
          {t('lounge.jumpPills.mentions', { n: mentionIds.length })}
        </button>
      )}
      <div
        ref={scroller}
        className="lng-messages"
        role="log"
        aria-label={t('lounge.messageList.messagesIn', { title })}
        aria-live="polite"
        aria-relevant="additions"
        onScroll={onScroll}
        onWheel={stopSettling}
        onTouchStart={stopSettling}
        onKeyDown={stopSettling}
        onPointerDown={stopSettling}
      >
        {loadFailed && (
          <p role="alert" className="lng-failed lng-history-failed">
            {t('lounge.messageList.loadFailed')}{' '}
            {actions.reloadMessages && (
              <button
                type="button"
                className="lng-link-btn"
                onClick={() => actions.reloadMessages?.(channelId)}
              >
                {t('lounge.messageList.retry')}
              </button>
            )}
          </p>
        )}
        <div className="lng-messages-sizer" style={{ height: v.getTotalSize() }}>
          {v.getVirtualItems().map((item) => {
            const row = rows[item.index];
            if (!row) return null;
            return (
              <div
                key={item.key}
                ref={v.measureElement}
                data-index={item.index}
                className="lng-row"
                style={{ transform: `translateY(${item.start}px)` }}
              >
                {row.kind === 'welcome' && isDm && (
                  <DmWelcome channelId={channelId} title={title} />
                )}
                {row.kind === 'welcome' && !isDm && (
                  <div className="lng-welcome">
                    <h2>{t('lounge.messageList.welcomeChannel', { title })}</h2>
                    <p>{t('lounge.messageList.channelStart', { title })}</p>
                    {canEditChannel && guildId && (
                      <div className="lng-welcome-actions">
                        <button
                          type="button"
                          className="lng-link-btn"
                          onClick={() => openDialog({ kind: 'editChannel', guildId, channelId })}
                        >
                          <Icon name="edit" size={16} /> {t('lounge.messageList.editChannel')}
                        </button>
                      </div>
                    )}
                  </div>
                )}
                {row.kind === 'date' && (
                  <div
                    className="lng-divider"
                    role="separator"
                    aria-label={formatDividerDate(row.iso)}
                  >
                    <span>{formatDividerDate(row.iso)}</span>
                  </div>
                )}
                {row.kind === 'new' && (
                  <div
                    className="lng-divider lng-divider-new"
                    role="separator"
                    aria-label={t('lounge.messageList.newMessagesDivider')}
                  >
                    <span>{t('lounge.messageList.newBadge')}</span>
                  </div>
                )}
                {row.kind === 'hidden' && (
                  <div className="lng-hidden-run">
                    <span>
                      {t('lounge.messageList.hiddenRun', {
                        count: row.count,
                        kind:
                          row.blocked && row.ignored ? 'both' : row.blocked ? 'blocked' : 'ignored',
                      })}
                    </span>
                    <button
                      type="button"
                      className="lng-link-btn"
                      onClick={() => setShownRuns((s) => new Set(s).add(row.key))}
                    >
                      {t('lounge.messageList.showHidden', { count: row.count })}
                    </button>
                  </div>
                )}
                {row.kind === 'message' && (
                  <MessageItem
                    message={row.message}
                    grouped={row.grouped}
                    replyTarget={
                      row.message.replyToId ? byId.get(row.message.replyToId) : undefined
                    }
                    replyState={replyState(row.message)}
                    guildId={guildId}
                    mentionsMe={mentionsMe(row.message)}
                    canManage={canManage}
                    canPin={canPin}
                    editing={editingId === row.message.id}
                    onDelete={actions.deleteMessage ? onDelete : undefined}
                    onPin={actions.pinMessage ? onPin : undefined}
                    onForward={actions.forwardMessage ? onForward : undefined}
                    onViewReactions={onViewReactions}
                    onSaveEdit={onSaveEdit}
                    onCancelEdit={onCancelEdit}
                    onVote={onVote}
                    onEndPoll={actions.endPoll ? onEndPoll : undefined}
                    onRetry={onRetry}
                    onDiscard={onDiscard}
                    onMarkUnread={actions.markUnread ? onMarkUnread : undefined}
                    bookmarked={!!bookmarks[row.message.id]}
                    onBookmark={onBookmark}
                    onRemind={onRemind}
                    onCreateThread={canThread ? onCreateThread : undefined}
                    onOpenThread={guildId ? onOpenThread : undefined}
                    onJumpToChannelMessage={
                      guildId ? (c, id) => gotoMessage(guildId, c, id) : undefined
                    }
                    nameColor={roleColor.get(row.message.author.id)}
                    nameDecor={roleDecor.get(row.message.author.id)}
                    resolvers={resolvers}
                    isOwn={row.message.author.id === me.id}
                    onReply={onReply}
                    onEdit={onEdit}
                    onReact={onReact}
                    onMentionClick={onMention}
                    onOpenProfile={onOpenProfile}
                    onJumpTo={jumpTo}
                  />
                )}
              </div>
            );
          })}
        </div>
        {loadingOlder && (
          <div className="lng-loading-older" role="status">
            {t('lounge.messageList.loadingEarlier')}
          </div>
        )}
      </div>
      {(!atBottom || atLatest === false) && (
        <button
          type="button"
          className="lng-jump"
          onClick={() => {
            stopSettling();
            if (atLatest === false && actions.jumpToPresent) {
              followPresent();
              actions.jumpToPresent(channelId);
              goto(guildId ?? '@me', channelId);
            } else scrollToEnd();
          }}
        >
          <span className="lng-jump-label">{t('lounge.messageList.viewingOlder')}</span>
          <span>
            {t('lounge.messageList.jumpToPresent')} <Icon name="chevron-down" size={16} />
          </span>
        </button>
      )}
      <DeleteMessageDialog
        message={deleting}
        onCancel={() => setDeleting(null)}
        onConfirm={() => {
          if (deleting) actions.deleteMessage?.(deleting.channelId, deleting.id);
          if (deleting?.id === editingId) onCancelEdit?.();
          setDeleting(null);
        }}
      />
      <ConfirmAction
        kind={endingPoll ? 'endPoll' : null}
        onCancel={() => setEndingPoll(null)}
        onConfirm={() => {
          if (endingPoll) actions.endPoll?.(endingPoll.channelId, endingPoll.id);
          setEndingPoll(null);
        }}
      />
      <PinMessageDialog
        message={pinning}
        pinned={!!pinning?.pinned}
        onCancel={() => setPinning(null)}
        onConfirm={() => {
          if (pinning) actions.pinMessage?.(pinning.channelId, pinning.id, !pinning.pinned);
          setPinning(null);
        }}
      />
      <ForwardDialog
        message={forwarding}
        onClose={() => setForwarding(null)}
        onForward={(targets, note) => {
          if (forwarding)
            actions.forwardMessage?.(
              {
                channelId: forwarding.channelId,
                messageId: forwarding.id,
                ...(guildId ? { guildId } : {}),
              },
              targets,
              note,
            );
        }}
      />
      <ReactorsModal
        message={reactors ? (byId.get(reactors.m.id) ?? reactors.m) : null}
        initialEmoji={reactors?.emoji}
        canManage={canManage}
        onClose={() => setReactors(null)}
      />
    </div>
  );
}
