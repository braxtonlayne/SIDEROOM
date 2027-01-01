import { act, screen, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { useStore } from '../../store';
import { http, HttpResponse, server } from '../../test/server';

import { at, baseHandlers, msg, seedLounge } from './gapsHelpers';

vi.mock('../../store/connect', () => ({
  connectGateway: vi.fn(),
  disconnectGateway: vi.fn(),
  getGateway: vi.fn(() => null),
}));

let visibility: DocumentVisibilityState = 'visible';
function setVisibility(next: DocumentVisibilityState) {
  visibility = next;
  act(() => void document.dispatchEvent(new Event('visibilitychange')));
}

function recordAcks() {
  const sent: string[] = [];
  server.use(
    http.post('*/api/v1/channels/:cid/messages/:mid/ack', ({ params }) => {
      sent.push(String(params.mid));
      return new HttpResponse(null, { status: 204 });
    }),
  );
  return sent;
}

describe('automatic read marks', () => {
  beforeEach(() => {
    baseHandlers();
    visibility = 'visible';
    Object.defineProperty(document, 'visibilityState', {
      configurable: true,
      get: () => visibility,
    });
  });
  // Drops the override; jsdom's own getter is on the prototype.
  afterEach(() => void Reflect.deleteProperty(document, 'visibilityState'));

  it('waits while the tab is hidden', async () => {
    visibility = 'hidden';
    const sent = recordAcks();
    seedLounge({ messages: [msg('100', { content: 'unseen' })] });
    at('/channels/g1/c1');
    const log = await screen.findByRole('log', { name: 'Messages in general' });
    expect(await within(log).findByText('unseen')).toBeInTheDocument();
    expect(sent).toEqual([]);
    setVisibility('visible');
    await vi.waitFor(() => expect(sent).toEqual(['100']));
  });

  it('waits while a phone shows the channel list instead of the chat', async () => {
    window.matchMedia = ((query: string) => ({
      matches: query.includes('max-width'),
      media: query,
      addEventListener() {},
      removeEventListener() {},
    })) as unknown as typeof window.matchMedia;
    try {
      const sent = recordAcks();
      seedLounge({ messages: [msg('100', { content: 'seen' })] });
      at('/channels/g1/c1');
      await vi.waitFor(() => expect(sent).toEqual(['100']));
      await userEvent.click(screen.getByRole('button', { name: 'Back to channels' }));
      // Past the one-second throttle, so a mark would be sent at once.
      await new Promise((resolve) => setTimeout(resolve, 1100));
      act(() =>
        useStore.getState().applyDispatch('MESSAGE_CREATE', msg('101', { content: 'unseen' })),
      );
      await new Promise((resolve) => setTimeout(resolve, 1100));
      expect(sent).toEqual(['100']);
    } finally {
      // @ts-expect-error restore jsdom default (no matchMedia)
      delete window.matchMedia;
    }
  });

  it('skips a failed message at the end of the channel', async () => {
    const sent = recordAcks();
    seedLounge({ messages: [msg('100', { content: 'delivered' })] });
    useStore.setState((s) => ({
      messages: {
        ...s.messages,
        'pending:n': msg('pending:n', {
          content: 'lost',
          local: { status: 'failed', nonce: 'n', error: 'x' },
        }),
      },
      windows: { c1: { ...s.windows['c1']!, pending: ['pending:n'] } },
    }));
    at('/channels/g1/c1');
    await vi.waitFor(() => expect(sent).toEqual(['100']));
    act(() => useStore.getState().applyDispatch('MESSAGE_CREATE', msg('101', { content: 'new' })));
    // The second mark waits out the one-second throttle.
    await vi.waitFor(() => expect(sent).toEqual(['100', '101']), { timeout: 3000 });
  });
});

describe('the NEW divider', () => {
  const two = () => [msg('100', { content: 'read' }), msg('101', { content: 'fresh' })];
  const readUpTo = (id: string) => ({
    c1: { channel_id: 'c1', last_message_id: id, mention_count: 0 },
  });
  beforeEach(() => {
    baseHandlers();
    recordAcks();
  });

  it('shows when the channel is known only after the page is drawn', async () => {
    seedLounge({ messages: two() });
    const { channels, channelIdsByGuild } = useStore.getState();
    useStore.setState({ channels: {}, channelIdsByGuild: {}, readStates: {} });
    at('/channels/g1/c1');
    await act(() => new Promise((resolve) => setTimeout(resolve, 50)));
    act(() => useStore.setState({ channels, channelIdsByGuild, readStates: readUpTo('100') }));
    const log = await screen.findByRole('log', { name: 'Messages in general' });
    expect(await within(log).findByRole('separator', { name: 'New messages' })).toBeInTheDocument();
  });

  it('shows in a direct message', async () => {
    seedLounge({
      messages: two(),
      channels: {
        c1: { id: 'c1', type: 1, recipients: [{ id: '2', username: 'bob' }] },
      },
    });
    useStore.setState({ channelIdsByGuild: { '@me': ['c1'] }, readStates: readUpTo('100') });
    at('/channels/@me/c1');
    const log = await screen.findByRole('log');
    expect(await within(log).findByRole('separator', { name: 'New messages' })).toBeInTheDocument();
  });
});

describe('read marks on opening', () => {
  const unread = () => [
    msg('100', { content: 'first' }),
    msg('101', { content: 'linked' }),
    msg('102', { content: 'newest' }),
  ];
  /** jsdom has no layout: gives the message list a height taller than its view. */
  const tallList = () => {
    for (const [name, px] of [
      ['scrollHeight', 5000],
      ['clientHeight', 800],
    ] as const)
      Object.defineProperty(HTMLElement.prototype, name, {
        configurable: true,
        get(this: HTMLElement) {
          return this.classList.contains('lng-messages') ? px : 0;
        },
      });
  };
  beforeEach(() => baseHandlers());
  afterEach(() => {
    Reflect.deleteProperty(HTMLElement.prototype, 'scrollHeight');
    Reflect.deleteProperty(HTMLElement.prototype, 'clientHeight');
  });

  it('marks nothing when a link opens in the middle of unread messages', async () => {
    tallList();
    const sent = recordAcks();
    seedLounge({ messages: unread() });
    at('/channels/g1/c1/101');
    const log = await screen.findByRole('log', { name: 'Messages in general' });
    expect(await within(log).findByText('linked')).toBeInTheDocument();
    await new Promise((resolve) => setTimeout(resolve, 600));
    expect(sent).toEqual([]);
  });

  it('marks a channel too short to scroll as read, opened by a link', async () => {
    const sent = recordAcks();
    seedLounge({ messages: unread() });
    at('/channels/g1/c1/101');
    await vi.waitFor(() => expect(sent).toEqual(['102']), { timeout: 3000 });
  });

  it('marks a channel opened at the bottom as read', async () => {
    const sent = recordAcks();
    seedLounge({ messages: unread() });
    at('/channels/g1/c1');
    await vi.waitFor(() => expect(sent).toEqual(['102']), { timeout: 3000 });
  });
});
