import { screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { http, HttpResponse, server } from '../../test/server';
import { useStore } from '../../store';
import { useStarters } from '../forum/starters';
import { threadCaps } from '../threads/threadCaps';
import { applyThreadDispatch, useThreads } from '../threads/threadStore';
import { at, baseHandlers, calls, msg, record, seedLounge } from './gapsHelpers';

vi.mock('../../store/connect', () => ({
  connectGateway: vi.fn(),
  disconnectGateway: vi.fn(),
  getGateway: vi.fn(() => null),
}));

const wireThread = (over: Record<string, unknown> = {}) => ({
  id: 't1',
  type: 11,
  guild_id: 'g1',
  parent_id: 'c1',
  name: 'Planning',
  owner_id: '1',
  member: {},
  thread_metadata: { archived: false, locked: false, archive_timestamp: '2026-01-01T00:00:00Z' },
  ...over,
});

/** The viewer owns the thread and nothing else: `bob` owns the server. */
function seedPlainOwner(timedOutUntil?: string) {
  seedLounge({
    messages: [msg('100')],
    roles: [
      {
        id: 'r1',
        guild_id: 'g1',
        name: 'talkers',
        color: 0,
        position: 1,
        // SEND_MESSAGES_IN_THREADS
        permissions: String(1n << 38n),
      },
    ],
    members: {
      'g1:1': {
        guild_id: 'g1',
        user_id: '1',
        roles: ['r1'],
        ...(timedOutUntil ? { communication_disabled_until: timedOutUntil } : {}),
      },
      'g1:2': { guild_id: 'g1', user_id: '2', roles: [] },
    },
  });
  useStore.setState((s) => ({
    guilds: { ...s.guilds, g1: { ...s.guilds['g1']!, owner_id: '2' } },
  }));
  useThreads.getState().upsert([wireThread()]);
}

async function openMenu() {
  at('/channels/g1/c1/threads/t1');
  const pane = await screen.findByRole('complementary', { name: 'Thread: Planning' });
  await userEvent.click(within(pane).getByRole('button', { name: 'Thread options' }));
}

describe('a thread owner without Manage Threads', () => {
  beforeEach(() => {
    baseHandlers();
    useThreads.getState().reset();
    server.use(
      http.get('*/api/v1/channels/t1/messages', () => HttpResponse.json([])),
      http.get('*/api/v1/users/@me/guilds/g1/settings', () =>
        HttpResponse.json({ muted: false, channel_overrides: [] }),
      ),
      http.patch('*/api/v1/channels/t1', async (ctx) => {
        await record('PATCH')(ctx);
        return HttpResponse.json(wireThread({ name: 'Trip' }));
      }),
    );
  });

  it('renames the thread, sending the name alone, and is offered no moderator controls', async () => {
    seedPlainOwner();
    await openMenu();
    await userEvent.click(await screen.findByRole('menuitem', { name: 'Thread settings' }));
    const dialog = await screen.findByRole('dialog', { name: 'Thread settings' });
    expect(within(dialog).queryByRole('switch', { name: /Lock thread/ })).not.toBeInTheDocument();
    expect(
      within(dialog).queryByRole('button', { name: 'Delete thread' }),
    ).not.toBeInTheDocument();
    const name = within(dialog).getByRole('textbox', { name: 'Thread name' });
    await userEvent.clear(name);
    await userEvent.type(name, 'Trip');
    await userEvent.click(within(dialog).getByRole('button', { name: 'Save' }));
    await waitFor(() =>
      expect(calls.find((c) => c.key === 'PATCH /channels/t1')?.body).toEqual({ name: 'Trip' }),
    );
  });

  it('closes the thread from its menu', async () => {
    seedPlainOwner();
    await openMenu();
    await userEvent.click(await screen.findByRole('menuitem', { name: 'Close thread' }));
    await waitFor(() =>
      expect(calls.find((c) => c.key === 'PATCH /channels/t1')?.body).toEqual({ archived: true }),
    );
  });

  it('is offered no change while timed out', async () => {
    seedPlainOwner(new Date(Date.now() + 3_600_000).toISOString());
    await openMenu();
    await screen.findByRole('menuitem', { name: 'Open full view' });
    expect(screen.queryByRole('menuitem', { name: 'Thread settings' })).not.toBeInTheDocument();
    expect(screen.queryByRole('menuitem', { name: 'Close thread' })).not.toBeInTheDocument();
  });
});

describe('thread controls by role', () => {
  const caps = (
    over: Partial<Parameters<typeof threadCaps>[0]> = {},
    thread: Partial<Parameters<typeof threadCaps>[0]['thread']> = {},
  ) =>
    threadCaps({
      thread: { ownerId: '1', archived: false, locked: false, ...thread },
      viewerId: '1',
      manageThreads: false,
      sendInThreads: true,
      forumPost: true,
      ...over,
    });

  it('lets the author close and tag, and only a moderator pin', () => {
    expect(caps()).toEqual({ edit: true, reopen: false, tags: true, pin: false, remove: true });
    expect(caps({ manageThreads: true, viewerId: '2' })).toMatchObject({ edit: true, pin: true });
    expect(caps({ viewerId: '2' })).toEqual({
      edit: false,
      reopen: false,
      tags: false,
      pin: false,
      remove: false,
    });
  });

  it('reopens as the server allows: anyone who may write, but only a moderator when locked', () => {
    expect(caps({ viewerId: '2' }, { archived: true }).reopen).toBe(true);
    expect(caps({}, { archived: true, locked: true }).reopen).toBe(false);
    expect(caps({ manageThreads: true }, { archived: true, locked: true }).reopen).toBe(true);
    expect(caps({ sendInThreads: false }, { archived: true }).reopen).toBe(false);
    expect(caps({}, { archived: true }).edit).toBe(false);
  });
});

describe('forum previews (p2-lounge-ui-13)', () => {
  const starter = { id: 'm1', text: 'old', thumb: null, reactions: 0 };
  const cached = () => useStarters.getState().byThread['t1'];

  beforeEach(() => {
    useThreads.getState().reset();
    useThreads.getState().upsert([wireThread()]);
    useStarters.setState({ byThread: { t1: starter } });
  });

  it('is forgotten when the first message is edited or removed, not when another one is', () => {
    applyThreadDispatch('MESSAGE_UPDATE', { id: 'm2', channel_id: 't1' });
    applyThreadDispatch('MESSAGE_CREATE', { id: 'm3', channel_id: 't1' });
    expect(cached()).toEqual(starter);
    applyThreadDispatch('MESSAGE_UPDATE', { id: 'm1', channel_id: 't1' });
    expect(cached()).toBeUndefined();
    useStarters.setState({ byThread: { t1: starter } });
    applyThreadDispatch('MESSAGE_DELETE_BULK', { ids: ['m1'], channel_id: 't1' });
    expect(cached()).toBeUndefined();
  });
});
