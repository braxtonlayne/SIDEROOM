import { act, fireEvent, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { http, HttpResponse, server } from '../../test/server';
import { useLoungeUi } from '../store';
import { at, baseHandlers, calls, msg, record, seedLounge } from './gapsHelpers';

vi.mock('../../store/connect', () => ({
  connectGateway: vi.fn(),
  disconnectGateway: vi.fn(),
  getGateway: vi.fn(() => null),
}));

const news = { id: 'c1', type: 5, guild_id: 'g1', name: 'news', position: 1 };

describe('announcement channels can publish (#55)', () => {
  beforeEach(() => {
    seedLounge({
      messages: [
        msg('100', { content: 'big news' }),
        msg('101', { content: 'old news', flags: 1 }),
      ],
      channels: { c1: news },
    });
    baseHandlers();
  });

  it('publishes a message from its menu, once', async () => {
    server.use(
      http.post('*/api/v1/channels/c1/messages/100/crosspost', async (ctx) => {
        await record('POST')(ctx);
        return HttpResponse.json({ ...msg('100', { content: 'big news' }), flags: 1 });
      }),
    );
    at('/channels/g1/c1');
    const log = await screen.findByRole('log');
    fireEvent.contextMenu(await within(log).findByText('big news'));
    await userEvent.click(await screen.findByRole('menuitem', { name: 'Publish' }));
    await waitFor(() =>
      expect(calls.some((c) => c.key === 'POST /channels/c1/messages/100/crosspost')).toBe(true),
    );
    await screen.findByText('Published to the channels that follow this one.');
    fireEvent.contextMenu(within(log).getByText('big news'));
    await screen.findByRole('menuitem', { name: 'Reply' });
    expect(screen.queryByRole('menuitem', { name: 'Publish' })).toBeNull();
  });

  it('does not offer to publish a message that was already published', async () => {
    at('/channels/g1/c1');
    const log = await screen.findByRole('log');
    fireEvent.contextMenu(await within(log).findByText('old news'));
    await screen.findByRole('menuitem', { name: 'Reply' });
    expect(screen.queryByRole('menuitem', { name: 'Publish' })).toBeNull();
  });

  it('turns automatic publishing on from Edit Channel', async () => {
    server.use(
      http.get('*/api/v1/guilds/g1/channels', () =>
        HttpResponse.json([
          {
            ...news,
            parent_id: null,
            nsfw: false,
            rate_limit_per_user: 0,
            topic: null,
            flags: 0,
            permission_overwrites: [],
          },
        ]),
      ),
      http.patch('*/api/v1/channels/c1', async (ctx) => {
        await record('PATCH')(ctx);
        return HttpResponse.json(news);
      }),
    );
    at('/channels/g1/c1');
    await screen.findByRole('log');
    act(() =>
      useLoungeUi.getState().openDialog({ kind: 'editChannel', guildId: 'g1', channelId: 'c1' }),
    );
    const dialog = await screen.findByRole('dialog', { name: 'Edit Channel' });
    await userEvent.click(await within(dialog).findByText('Publish every message automatically'));
    await waitFor(() =>
      expect(calls.find((c) => c.key === 'PATCH /channels/c1')?.body).toEqual({ flags: 1 << 24 }),
    );
  });
});
