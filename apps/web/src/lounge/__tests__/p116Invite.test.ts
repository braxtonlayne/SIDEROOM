/**
 * Wave 116 (p3-lounge-1): the invite message's nonce fits the server's 25 characters with a real account id.
 */
import { http, HttpResponse, server } from '../../test/server';
import { sendServerInvite } from '../shell/userMenu';

describe('sendServerInvite', () => {
  it('sends the invite to an account with an 18-digit id', async () => {
    let nonce = '';
    server.use(
      http.get('*/api/v1/sr/csrf', () => HttpResponse.json({ token: 't' })),
      http.post('*/api/v1/channels/c1/invites', () => HttpResponse.json({ code: 'abc123' })),
      http.post('*/api/v1/users/@me/channels', () =>
        HttpResponse.json({ id: 'd1', type: 1, recipients: [] }),
      ),
      http.post('*/api/v1/channels/d1/messages', async ({ request }) => {
        nonce = ((await request.json()) as { nonce: string }).nonce;
        return HttpResponse.json({ id: '9' });
      }),
    );
    await sendServerInvite('c1', '123456789012345678');
    expect(nonce).not.toBe('');
    expect(nonce.length).toBeLessThanOrEqual(25);
  });
});
