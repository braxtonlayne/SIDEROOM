/**
 * Wave 116 (WEBMSG-10, p2-lounge-ui-6): an upload clears only what it sent, and Schedule says it is text only.
 */
import { screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { http, HttpResponse, server } from '../../test/server';
import { at, baseHandlers, calls, msg, record, seedLounge } from './gapsHelpers';

const posted = () => calls.filter((c) => c.key === 'POST /channels/c1/messages');

describe('composer', () => {
  beforeEach(() => {
    seedLounge({ messages: [msg('101', { content: 'hello' })] });
    baseHandlers();
  });

  it('keeps what was typed while a file uploaded, and does not send the caption twice', async () => {
    let release: () => void = () => undefined;
    const held = new Promise<void>((r) => {
      release = r;
    });
    server.use(
      http.post('*/api/v1/channels/c1/attachments', async ({ request }) => {
        const body = (await request.json()) as { files: { id: string }[] };
        return HttpResponse.json({
          attachments: body.files.map((f) => ({
            id: f.id,
            upload_id: 'u1',
            upload_url: '/storage/put/u1',
            upload_filename: 'abc/cat.png',
            upload_url_expires_in: 900,
            max_size: 10_000_000,
          })),
        });
      }),
      http.put('*/storage/put/u1', async () => {
        await held;
        return new HttpResponse(null, { status: 200 });
      }),
      http.post('*/api/v1/channels/c1/attachments/u1/complete', () =>
        HttpResponse.json({ id: 'u1', filename: 'cat.png', size: 4, url: '/cdn/x' }),
      ),
      http.post('*/api/v1/channels/c1/messages', async (ctx) => {
        await record('POST')(ctx);
        return HttpResponse.json(msg('300', { content: 'caption' }));
      }),
    );
    at('/channels/g1/c1');
    const box = await screen.findByRole('textbox', { name: 'Message #general' });
    await userEvent.upload(
      await screen.findByTestId('file-input'),
      new File(['abcd'], 'cat.png', { type: 'image/png' }),
    );
    await userEvent.type(box, 'caption');
    await userEvent.click(screen.getByRole('button', { name: 'Send message' }));
    expect(box).toHaveValue('');
    await userEvent.type(box, 'the next one');
    release();
    await waitFor(() => expect(posted()).toHaveLength(1));
    expect((posted()[0]!.body as { content: string }).content).toBe('caption');
    await waitFor(() => expect(screen.queryByRole('list', { name: 'Files to upload' })).toBeNull());
    expect(box).toHaveValue('the next one');
  });

  it('does not offer to schedule a message with a file, and keeps the file', async () => {
    at('/channels/g1/c1');
    const box = await screen.findByRole('textbox', { name: 'Message #general' });
    await userEvent.type(box, 'later');
    const schedule = screen.getByRole('button', { name: 'Schedule message' });
    expect(schedule).not.toHaveAttribute('aria-disabled');
    await userEvent.upload(
      await screen.findByTestId('file-input'),
      new File(['abcd'], 'cat.png', { type: 'image/png' }),
    );
    expect(schedule).toHaveAttribute('aria-disabled', 'true');
    await userEvent.click(schedule);
    expect(screen.queryByRole('dialog')).toBeNull();
    const tray = screen.getByRole('list', { name: 'Files to upload' });
    expect(within(tray).getByText('cat.png')).toBeInTheDocument();
    expect(box).toHaveValue('later');
  });
});
