import type { Channel, ReadState } from '../../store';
import { HOME } from '../channels';
import { isMuted, type GuildNotif } from '../shell/notifSettings';

export interface UnreadRow {
  channelId: string;
  guildId: string | undefined;
  name: string;
  mentions: number;
}

const newer = (a: string, b: string | null): boolean => {
  if (b === null) return true;
  try {
    return BigInt(a) > BigInt(b);
  } catch {
    return a > b;
  }
};

/** The server, the channel or anything above it (a thread's channel, the category) is muted. */
function muted(
  channel: Channel,
  channels: Record<string, Channel>,
  notif: GuildNotif | undefined,
): boolean {
  if (!notif) return false;
  if (isMuted(notif)) return true;
  for (let c: Channel | undefined = channel; c; c = c.parent_id ? channels[c.parent_id] : undefined)
    if (isMuted(notif.channels[c.id])) return true;
  return false;
}

/**
 * Channels with something unread (LNG-NTF-006): unread mentions, or a newest message past the read
 * marker. Mentions first, then the most recent activity. As on Discord, a muted channel or server is
 * left out unless it holds a mention of the viewer.
 */
export function unreadRows(
  channels: Record<string, Channel>,
  readStates: Record<string, ReadState>,
  mutes: Record<string, GuildNotif> = {},
): UnreadRow[] {
  const rows: (UnreadRow & { last: string })[] = [];
  // Every channel, not every read state: a channel never opened has none and is unread.
  for (const ch of Object.values(channels)) {
    const rs = readStates[ch.id];
    if (ch.type === 4 || ch.type === 2) continue;
    const last = ch.last_message_id ?? '';
    const mentions = rs?.mention_count ?? 0;
    const unread = mentions > 0 || (last !== '' && newer(last, rs?.last_message_id ?? null));
    if (!unread || (mentions === 0 && muted(ch, channels, mutes[ch.guild_id ?? HOME]))) continue;
    const dmName = ch.recipients?.map((u) => u.global_name ?? u.username).join(', ');
    rows.push({
      channelId: ch.id,
      guildId: ch.guild_id,
      name: ch.name ?? dmName ?? ch.id,
      mentions,
      last,
    });
  }
  rows.sort((a, b) => b.mentions - a.mentions || (newer(a.last, b.last) ? -1 : 1));
  return rows.map((r) => ({
    channelId: r.channelId,
    guildId: r.guildId,
    name: r.name,
    mentions: r.mentions,
  }));
}
