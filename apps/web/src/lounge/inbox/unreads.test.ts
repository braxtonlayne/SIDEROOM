import { describe, expect, it } from 'vitest';
import type { Channel, ReadState } from '../../store';
import { unreadRows } from './unreads';

const ch = (id: string, over: Partial<Channel> = {}): Channel =>
  ({ id, type: 0, guild_id: 'g1', name: `chan-${id}`, last_message_id: '100', ...over }) as Channel;
const rs = (id: string, last: string | null, mentions = 0): ReadState => ({
  channel_id: id,
  last_message_id: last,
  mention_count: mentions,
});

describe('unreadRows', () => {
  it('lists unread channels, mentions first, skipping read, voice and category channels', () => {
    const channels = {
      a: ch('a'),
      b: ch('b'),
      c: ch('c'),
      v: ch('v', { type: 2 }),
      k: ch('k', { type: 4 }),
      d: ch('d', { guild_id: undefined, name: null, recipients: [{ id: '2', username: 'bob' }] }),
    };
    const read = {
      a: rs('a', '100'), // read
      b: rs('b', '50'), // newer message
      c: rs('c', '100', 2), // mentions
      v: rs('v', null, 1),
      k: rs('k', null, 1),
      d: rs('d', null),
    };
    const rows = unreadRows(channels, read);
    expect(rows.map((r) => r.channelId)).toEqual(['c', 'b', 'd']);
    expect(rows[0]).toMatchObject({ mentions: 2, name: 'chan-c', guildId: 'g1' });
    expect(rows[2]).toMatchObject({ name: 'bob', guildId: undefined });
  });
});

describe('unreadRows without a read state', () => {
  it('lists a channel that was never opened, and not one that has no message yet', () => {
    const rows = unreadRows({ n: ch('n'), e: ch('e', { last_message_id: null }) }, {});
    expect(rows.map((r) => r.channelId)).toEqual(['n']);
  });
});

describe('unreadRows and mute settings', () => {
  const notif = (muted: boolean, channels: string[] = []) => ({
    muted,
    channels: Object.fromEntries(channels.map((id) => [id, { muted: true }])),
  });
  const channels = {
    cat: ch('cat', { type: 4 }),
    m: ch('m'),
    under: ch('under', { parent_id: 'cat' }),
    ping: ch('ping'),
    open: ch('open'),
    other: ch('other', { guild_id: 'g2' }),
  };
  const read = { ping: rs('ping', '100', 1) };

  it('leaves muted channels and servers out unless they mention the viewer', () => {
    const mutes = { g1: notif(false, ['m', 'cat', 'ping']), g2: notif(true) };
    const rows = unreadRows(channels, read, mutes as never);
    expect(rows.map((r) => r.channelId)).toEqual(['ping', 'open']);
  });
});
