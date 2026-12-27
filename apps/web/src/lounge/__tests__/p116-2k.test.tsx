// Wave 116 group 2K: signed emoji and sticker URLs end, spoiler files are covered, and "Play animated emoji: never"
// draws a still picture.
import { act, render, renderHook, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { http, HttpResponse, server } from '../../test/server';
import { DEFAULT_PREFS, usePrefsStore } from '../../settings/user/prefs';
import { toLoungeAttachment } from '../liveMap';
import { AttachmentList } from '../msg/Attachments';
import { CustomEmoji, fetchEmojiUrl, resetEmojiUrls } from '../msg/CustomEmoji';
import { createSignedUrlCache, useSignedUrl } from '../msg/signedUrl';
import { resetStickerCache, stickerUrl } from '../msg/Sticker';

const HOUR = 60 * 60_000;
const inAnHour = () => Math.floor((Date.now() + HOUR) / 1000);

beforeEach(() => {
  resetEmojiUrls();
  resetStickerCache();
  usePrefsStore.setState({ prefs: { ...DEFAULT_PREFS } });
});
afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe('signed emoji and sticker URLs', () => {
  it('asks again for a URL that is about to end', async () => {
    let n = 0;
    const answer = () => HttpResponse.json({ url: `/cdn/x.png?n=${++n}`, expires_at: inAnHour() });
    server.use(
      http.get('*/api/v1/sr/emojis/5/url', answer),
      http.get('*/api/v1/guilds/g1/stickers/9/url', answer),
    );
    vi.useFakeTimers({ toFake: ['Date'] });
    const emoji = await fetchEmojiUrl('5');
    const sticker = await stickerUrl('g1', '9');
    expect(await fetchEmojiUrl('5')).toBe(emoji);
    expect(await stickerUrl('g1', '9')).toBe(sticker);
    vi.setSystemTime(Date.now() + HOUR + 60_000);
    expect(await fetchEmojiUrl('5')).not.toBe(emoji);
    expect(await stickerUrl('g1', '9')).not.toBe(sticker);
  });

  it('replaces the URL of a picture that stays on screen', async () => {
    vi.useFakeTimers();
    const cache = createSignedUrlCache();
    let n = 0;
    const fetcher = () => Promise.resolve({ url: `u${++n}`, expires_at: inAnHour() });
    const { result } = renderHook(() => useSignedUrl(cache, 'k', () => cache.get('k', fetcher)));
    await act(() => vi.advanceTimersByTimeAsync(0));
    expect(result.current).toBe('u1');
    await act(() => vi.advanceTimersByTimeAsync(56 * 60_000));
    expect(result.current).toBe('u2');
  });

  it('does not ask over and over when the device clock is far ahead', async () => {
    const cache = createSignedUrlCache();
    let n = 0;
    const fetcher = () => Promise.resolve({ url: `u${++n}`, expires_at: 1 });
    await cache.get('k', fetcher);
    expect(await cache.get('k', fetcher)).toBe('u1');
  });
});

describe('spoiler attachments', () => {
  const attachment = (id: string, filename: string, type: string) =>
    toLoungeAttachment(
      { id, filename, size: 10, url: `/cdn/a/${id}`, content_type: type } as never,
      Date.now(),
    );

  it.each([
    ['video', 'SPOILER_a.mp4', 'video/mp4', 'video'],
    ['audio', 'SPOILER_a.mp3', 'audio/mpeg', 'audio'],
    ['file', 'SPOILER_a.txt', 'text/plain', 'a[download]'],
  ])('covers a %s until it is opened', async (_kind, filename, type, selector) => {
    render(<AttachmentList attachments={[attachment('1', filename, type)]} />);
    expect(document.querySelector(selector)).toBeNull();
    await userEvent.click(screen.getByRole('button', { name: 'Reveal spoiler file' }));
    expect(document.querySelector(selector)).not.toBeNull();
  });

  it('keeps a covered picture out of the media viewer', async () => {
    render(
      <AttachmentList
        attachments={[
          attachment('1', 'a.png', 'image/png'),
          attachment('2', 'SPOILER_b.png', 'image/png'),
        ]}
      />,
    );
    await userEvent.click(screen.getByRole('button', { name: 'Open image a.png' }));
    expect(screen.getByRole('button', { name: 'Next image' })).toBeDisabled();
  });
});

describe('Play animated emoji', () => {
  it('draws the first frame when set to never', async () => {
    vi.stubGlobal(
      'Image',
      class {
        crossOrigin = '';
        naturalWidth = 1;
        naturalHeight = 1;
        onload: (() => void) | null = null;
        onerror: (() => void) | null = null;
        set src(_value: string) {
          queueMicrotask(() => this.onload?.());
        }
      },
    );
    vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockReturnValue({
      drawImage: () => undefined,
    } as never);
    vi.spyOn(HTMLCanvasElement.prototype, 'toDataURL').mockReturnValue('data:image/png,still');
    server.use(
      http.get('*/api/v1/sr/emojis/7/url', () => HttpResponse.json({ url: '/cdn/moving.gif' })),
    );
    usePrefsStore.setState({ prefs: { ...DEFAULT_PREFS, emojiAnimation: 'never' } });
    render(<CustomEmoji id="7" name="party" animated />);
    await waitFor(() =>
      expect(screen.getByRole('img')).toHaveAttribute('src', 'data:image/png,still'),
    );
  });
});
