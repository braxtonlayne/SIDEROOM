// The control bar over a link party: the time and the viewer's sound come from the external stage, not from the
// Cinema session, which plays nothing then.
import { render, screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { vi } from 'vitest';
import { PartyController } from '../controller';
import { ControlBar } from '../ControlBar';
import { externalHost } from '../externalHost';
import type { ExternalBackend } from '../externalPlayers';
import { setPartyController } from '../runtime';
import type { PartyMedia } from '../types';
import { FakePlayer, FakeServer, MEDIA, deps } from './fakes';

const LINK: PartyMedia = {
  ...MEDIA,
  duration_ms: null,
  kind: 'direct',
  url: 'https://cdn.example.net/a.mp4',
};

const host = externalHost();
afterEach(() => {
  setPartyController(null);
  host.reset();
});

it('skips from the stage position and sets the stage volume', async () => {
  const server = new FakeServer(() => Date.now(), '1', { media: LINK });
  const c = new PartyController(deps(server, new FakePlayer(() => Date.now())));
  setPartyController(c);
  await c.open('900');
  const setVolume = vi.fn();
  const backend: ExternalBackend = {
    positionMs: () => 30_000,
    paused: () => true,
    waiting: () => false,
    play: () => Promise.resolve(true),
    pause: () => undefined,
    seekMs: () => undefined,
    setRate: () => undefined,
    setVolume,
    subscribe: () => () => undefined,
    dispose: () => undefined,
  };
  host.setMedia(LINK);
  host.attach(backend);
  render(<ControlBar onFullscreen={vi.fn()} canFullscreen={false} onShare={vi.fn()} />);
  await userEvent.click(screen.getByRole('button', { name: 'Forward 10 seconds' }));
  expect(server.commands.at(-1)).toMatchObject({ action: 'seek', position_ms: 40_000 });
  await userEvent.click(screen.getByRole('button', { name: 'Mute' }));
  expect(setVolume).toHaveBeenLastCalledWith(1, true);
});
