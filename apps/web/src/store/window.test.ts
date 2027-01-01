import { http, HttpResponse, server } from '../test/server';
import { readingAt } from './reading';
import { resetStore, useStore } from './store';
import type { Message } from './types';

const me = { id: '1', username: 'me' };
const bob = { id: '2', username: 'bob' };
const msg = (id: string, over: Partial<Message> = {}): Message => ({
  id,
  channel_id: 'c1',
  author: bob,
  content: `m${id}`,
  timestamp: '2026-01-01T00:00:00Z',
  ...over,
});
const span = (from: number, to: number) =>
  Array.from({ length: to - from + 1 }, (_, i) => msg(String(from + i)));

const win = () => useStore.getState().windows['c1']!;
const dispatch = (event: string, data: unknown) => useStore.getState().applyDispatch(event, data);

function seed(list: Message[], over: Partial<ReturnType<typeof win>> = {}) {
  useStore.setState({
    currentUserId: '1',
    users: { '1': me, '2': bob },
    channels: { c1: { id: 'c1', type: 0, guild_id: 'g1', last_message_id: list.at(-1)?.id } },
    windows: {
      c1: {
        ids: list.map((m) => m.id),
        pending: [],
        hasMoreBefore: false,
        atLatest: true,
        loading: false,
        error: null,
        ...over,
      },
    },
    messages: Object.fromEntries(list.map((m) => [m.id, m])),
  });
}

/** History requests answer with `pages(query)`; `gate` holds them back until `open()`. */
function history(pages: (q: URLSearchParams) => Message[], held = false) {
  const queries: string[] = [];
  let open = () => {};
  const gate = held ? new Promise<void>((resolve) => (open = resolve)) : Promise.resolve();
  server.use(
    http.get('*/api/v1/channels/c1/messages', async ({ request }) => {
      const url = new URL(request.url);
      queries.push(url.search);
      await gate;
      return HttpResponse.json([...pages(url.searchParams)].reverse());
    }),
  );
  return { queries, open: () => open() };
}

/** Records the read marks sent. */
function acks() {
  const sent: string[] = [];
  server.use(
    http.post('*/api/v1/channels/:cid/messages/:mid/ack', ({ params }) => {
      sent.push(`${String(params.cid)}/${String(params.mid)}`);
      return new HttpResponse(null, { status: 204 });
    }),
    http.post('*/api/v1/read-states/ack-bulk', async ({ request }) => {
      const body = (await request.json()) as {
        read_states: { channel_id: string; message_id: string }[];
      };
      for (const r of body.read_states) sent.push(`${r.channel_id}/${r.message_id}`);
      return new HttpResponse(null, { status: 204 });
    }),
  );
  return sent;
}

beforeEach(() => {
  resetStore();
  server.use(http.get('*/api/v1/sr/csrf', () => HttpResponse.json({ token: 't' })));
});

describe('message window', () => {
  it('keeps a message that arrives while a stale window is fetched, also in a jumped window', async () => {
    seed(span(100, 101), { stale: true, atLatest: false });
    const h = history(() => span(90, 101), true);
    const load = useStore.getState().loadInitialMessages('c1');
    dispatch('MESSAGE_CREATE', msg('102'));
    h.open();
    await load;
    expect(win().atLatest).toBe(true);
    expect(win().ids.at(-1)).toBe('102');
    expect(useStore.getState().messages['102']).toBeDefined();
  });

  it('brings a reader of old messages back to the present when they send', async () => {
    seed(span(100, 101), { atLatest: false });
    history(() => span(200, 201));
    server.use(http.post('*/api/v1/channels/c1/messages', () => HttpResponse.json(msg('202'))));
    const sent = useStore.getState().sendMessage('c1', 'hello');
    expect(win().pending).toHaveLength(1);
    await sent;
    await vi.waitFor(() => expect(win().ids).toEqual(['200', '201', '202']));
    expect(win().atLatest).toBe(true);
  });

  it('still reads the history of a channel first touched by a send', async () => {
    seed([]);
    useStore.setState({ windows: {} });
    server.use(
      http.post('*/api/v1/channels/c1/messages', () =>
        HttpResponse.json(msg('60', { author: me })),
      ),
    );
    await useStore.getState().sendMessage('c1', 'hi');
    history(() => span(58, 60));
    await useStore.getState().loadInitialMessages('c1');
    expect(win().ids).toEqual(['58', '59', '60']);
  });

  it('fetches the place being read again after a new session, not the newest page', async () => {
    seed(span(100, 101), { stale: true });
    useStore.setState((s) => ({
      channels: { c1: { ...s.channels['c1']!, last_message_id: '900' } },
    }));
    readingAt.set('c1', '100');
    const h = history(() => span(80, 130));
    await useStore.getState().loadInitialMessages('c1');
    expect(h.queries[0]).toContain('around=100');
    expect(win().ids).toContain('100');
    expect(win().atLatest).toBe(false);
  });

  it('deletes nothing under a reader when the window is full', () => {
    seed(span(1000, 1299));
    readingAt.set('c1', '1000');
    dispatch('MESSAGE_CREATE', msg('1300'));
    expect(win().ids).toHaveLength(300);
    expect(win().ids[0]).toBe('1000');
    expect(win().atLatest).toBe(false);
    expect(useStore.getState().messages['1000']).toBeDefined();
  });

  // `ex=1` is long past by any clock: only the age of the fetch may decide.
  const expiring = {
    attachments: [{ id: 'a', filename: 'a.png', size: 1, url: '/cdn/a.png?ex=1&sig=s' }],
  };

  it('asks once for a window just fetched, whatever the device clock says about its links', async () => {
    seed([]);
    useStore.setState({ windows: {} });
    const h = history(() => [msg('100', expiring)]);
    await useStore.getState().loadInitialMessages('c1');
    await useStore.getState().loadInitialMessages('c1');
    expect(h.queries).toHaveLength(1);
  });

  it('fetches a window again, once, when its file links are a day old', async () => {
    seed([msg('100', expiring)], { fetchedAt: Date.now() - 23 * 60 * 60 * 1000 - 1000 });
    const h = history(() => [msg('100', expiring)]);
    await useStore.getState().loadInitialMessages('c1');
    await useStore.getState().loadInitialMessages('c1');
    expect(h.queries).toHaveLength(1);
  });

  it('still goes to a linked message when a reconnect replaces the request for it', async () => {
    seed(span(200, 201));
    useStore.setState({ channelIdsByGuild: { g1: ['c1'] } });
    const h = history((q) => (q.has('around') ? span(75, 125) : span(200, 201)), true);
    const jump = useStore.getState().loadAroundMessage('c1', '100');
    dispatch('SR_RESYNC', { scope: 'guild', guild_id: 'g1' });
    const reload = useStore.getState().loadInitialMessages('c1');
    h.open();
    await Promise.all([jump, reload]);
    expect(h.queries[1]).toContain('around=100');
    expect(win().ids).toContain('100');
    expect(win()).toMatchObject({ loading: false, stale: false, atLatest: false });
  });

  it('drops an answer asked for before a reconnect, and does not stay loading', async () => {
    seed(span(100, 101), { stale: true });
    useStore.setState({ channelIdsByGuild: { g1: ['c1'] } });
    const h = history(() => span(100, 101), true);
    const load = useStore.getState().loadInitialMessages('c1');
    dispatch('SR_RESYNC', { scope: 'guild', guild_id: 'g1' });
    h.open();
    await load;
    expect(win()).toMatchObject({ loading: false, stale: true });
  });

  it('brings a reader of old messages to the present when they retry a failed send', async () => {
    seed(span(100, 101), { atLatest: false, pending: ['pending:n'] });
    useStore.setState((s) => ({
      messages: {
        ...s.messages,
        'pending:n': msg('pending:n', {
          author: me,
          local: { status: 'failed', nonce: 'n', error: 'x' },
        }),
      },
    }));
    history(() => span(200, 201));
    server.use(
      http.post('*/api/v1/channels/c1/messages', () =>
        HttpResponse.json(msg('202', { author: me })),
      ),
    );
    await useStore.getState().retryMessage('c1', 'n');
    await vi.waitFor(() => expect(win().ids).toEqual(['200', '201', '202']));
    expect(win().pending).toEqual([]);
  });

  it('counts the viewer’s own poll vote once', async () => {
    const poll = {
      question: { text: 'q' },
      answers: [{ answer_id: 1, poll_media: { text: 'a' } }],
      allow_multiselect: false,
      results: { is_finalized: false, answer_counts: [{ id: 1, count: 0, me_voted: false }] },
    };
    seed([msg('100', { poll } as Partial<Message>)]);
    server.use(
      http.put(
        '*/api/v1/channels/c1/polls/100/answers/1/voters/@me',
        () => new HttpResponse(null, { status: 204 }),
      ),
    );
    const vote = useStore.getState().votePoll('c1', '100', 1, true);
    dispatch('MESSAGE_POLL_VOTE_ADD', {
      channel_id: 'c1',
      message_id: '100',
      user_id: '1',
      answer_id: 1,
    });
    await vote.catch(() => undefined);
    expect(useStore.getState().messages['100']?.poll?.results?.answer_counts[0]?.count).toBe(1);
  });
});

describe('read marks', () => {
  it('marks a channel that was never opened as read when asked to', async () => {
    seed([]);
    useStore.setState({
      windows: {},
      channels: {
        c1: { id: 'c1', type: 0, last_message_id: '50' },
        c2: { id: 'c2', type: 0, last_message_id: '60' },
      },
    });
    const sent = acks();
    useStore.getState().markChannelsRead(['c1', 'c2']);
    await vi.waitFor(() => expect(sent).toEqual(['c1/50', 'c2/60']));
    expect(useStore.getState().readStates['c2']?.last_message_id).toBe('60');
  });

  it('does not let a waiting read mark undo Mark Unread', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    try {
      seed(span(100, 101));
      const sent = acks();
      useStore.getState().ackChannel('c1');
      dispatch('MESSAGE_CREATE', msg('102'));
      // Inside the throttle window: this one waits.
      useStore.getState().ackChannel('c1');
      await useStore.getState().markUnread('c1', '101');
      await vi.advanceTimersByTimeAsync(5000);
      expect(sent).not.toContain('c1/102');
      expect(useStore.getState().readStates['c1']?.last_message_id).toBe('100');
    } finally {
      vi.useRealTimers();
    }
  });
});

describe('queued read marks', () => {
  it('covers what was on screen when asked for, not what arrived afterwards', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    try {
      seed(span(100, 101));
      const sent = acks();
      useStore.getState().ackChannel('c1');
      dispatch('MESSAGE_CREATE', msg('102'));
      useStore.getState().ackChannel('c1');
      // The reader has gone by the time this one arrives.
      dispatch('MESSAGE_CREATE', msg('103'));
      await vi.advanceTimersByTimeAsync(5000);
      await vi.waitFor(() => expect(sent).toEqual(['c1/101', 'c1/102']));
    } finally {
      vi.useRealTimers();
    }
  });
});
