import { fireEvent, render, screen } from '@testing-library/react';
import { createMemoryHistory, RouterProvider } from '@tanstack/react-router';
import { axeViolations } from '../../../../../packages/ui/src/test-axe';
import { createPublicRouter } from '../../test/publicRouter';
import { http, HttpResponse, server } from '../../test/server';

function at(path: string) {
  const router = createPublicRouter(path, createMemoryHistory({ initialEntries: [path] }));
  render(<RouterProvider router={router} />);
  return router;
}

const press = async () =>
  fireEvent.click(await screen.findByRole('button', { name: "This wasn't me" }));

describe('email change cancel page (/email-change/cancel?token=)', () => {
  beforeEach(() => {
    server.use(http.get('*/api/v1/sr/csrf', () => HttpResponse.json({ token: 'csrf-test' })));
  });

  it('changes nothing until the button is pressed', async () => {
    const posted: unknown[] = [];
    server.use(
      http.post('*/api/v1/sr/auth/email/cancel', async ({ request }) => {
        posted.push(await request.json());
        return HttpResponse.json({ outcome: 'cancelled' });
      }),
    );
    at('/email-change/cancel?token=tok0');
    expect(await screen.findByText(/Nothing has happened yet/)).toBeInTheDocument();
    await new Promise((done) => setTimeout(done, 50));
    expect(posted).toEqual([]);
    expect(await axeViolations(document.body)).toEqual([]);
  });

  it('posts the token once and says what happened', async () => {
    const posted: unknown[] = [];
    server.use(
      http.post('*/api/v1/sr/auth/email/cancel', async ({ request }) => {
        posted.push(await request.json());
        return HttpResponse.json({ outcome: 'cancelled' });
      }),
    );
    at('/email-change/cancel?token=tok1');
    await press();
    expect(
      await screen.findByText(/change is cancelled and your email is unchanged/),
    ).toBeInTheDocument();
    expect(posted).toEqual([{ token: 'tok1' }]);
    expect(await axeViolations(document.body)).toEqual([]);
  });

  it.each([
    [
      { outcome: 'restored', email: 'old@example.test' },
      'Email restored',
      /Your email is back to old@example\.test\. Every device and trusted device was signed out/,
    ],
    [{ outcome: 'signed_out' }, 'Devices signed out', /Every device was signed out and any/],
    [{ outcome: 'address_taken' }, 'Contact the operator', /now used by another account/],
  ])('says what the link did: %o', async (answer, title, text) => {
    server.use(http.post('*/api/v1/sr/auth/email/cancel', () => HttpResponse.json(answer)));
    at('/email-change/cancel?token=tok2');
    await press();
    expect(await screen.findByText(text)).toBeInTheDocument();
    expect(screen.getByRole('heading', { level: 1, name: title })).toBeInTheDocument();
    expect(await axeViolations(document.body)).toEqual([]);
  });

  it('explains an invalid or used link', async () => {
    server.use(
      http.post('*/api/v1/sr/auth/email/cancel', () =>
        HttpResponse.json(
          { errors: { token: { _errors: [{ code: 'invalid', message: 'x' }] } } },
          { status: 400 },
        ),
      ),
    );
    at('/email-change/cancel?token=old');
    await press();
    expect(await screen.findByRole('alert')).toHaveTextContent(
      'invalid, has expired, or was already used',
    );
  });

  it('asks for the full link when the token is missing', async () => {
    at('/email-change/cancel');
    expect(await screen.findByRole('alert')).toHaveTextContent('missing its token');
  });
});
