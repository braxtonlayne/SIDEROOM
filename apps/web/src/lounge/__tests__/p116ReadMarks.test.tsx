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
