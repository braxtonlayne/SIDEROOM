import { render, screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, expect, it, vi } from 'vitest';
import { axeViolations } from '../../../../../../packages/ui/src/test-axe';
import { ApiError } from '../../../api/client';
import { useVoiceSession } from '../../session';
import { JukeboxStrip } from '../JukeboxStrip';
import type { JukeboxApi, JukeboxState } from '../types';

const base: JukeboxState = {
  channel_id: '9',
  active: true,
  mode: 'synced',
  version: 3,
  server_now_ms: Date.now(),
  position_ms: 1_000,
  started_at_ms: Date.now() - 1_000,
  paused: false,
  current: { id: '1', state: 'playing', playable: false, duration_ms: 60_000 },
  queue: [
    { id: '2', state: 'queued', playable: true, title: 'Next one', artist: 'Band' },
    { id: '3', state: 'queued', playable: false },
  ],
  votes: 1,
  votes_needed: 2,
  my_vote: false,
  listeners: 2,
  i_am_dj: false,
  can_queue: true,
  can_control: true,
};

function api(): JukeboxApi {
  return {
    listen: vi.fn(async () => base),
    state: vi.fn(async () => base),
    voteSkip: vi.fn(async () => ({ ...base, my_vote: true, votes: 2 })),
    leave: vi.fn(async () => base),
    library: vi.fn(async () => ({ items: [], total: 0 })),
  } as unknown as JukeboxApi;
}

HTMLMediaElement.prototype.pause = () => undefined;
HTMLMediaElement.prototype.play = () => Promise.resolve();

describe('JukeboxStrip', () => {
  it('offers to listen first, then shows the queue with not-shared rows, with no axe violations', async () => {
    const a = api();
    const { container } = render(<JukeboxStrip channelId="9" meId="1" api={a} />);
    await userEvent.click(await screen.findByRole('button', { name: 'Listen along' }));
    expect((await screen.findByTestId('jukebox-now')).textContent).toBe('Not shared with you');
    expect(screen.getByText('Next one – Band')).toBeTruthy();
    expect(screen.getByRole('button', { name: /Vote to skip \(1\/2\)/ })).toBeTruthy();
    expect(await axeViolations(container)).toEqual([]);
  });

  it('goes on playing for a member in the call when the strip is gone, until the call ends', async () => {
    const a = api();
    useVoiceSession.setState({ channelId: '9', status: 'connected' });
    const view = render(<JukeboxStrip channelId="9" meId="1" api={a} />);
    await userEvent.click(await screen.findByRole('button', { name: 'Listen along' }));
    await screen.findByTestId('jukebox-now');
    view.unmount();
    expect(a.leave).not.toHaveBeenCalled();
    useVoiceSession.setState({ channelId: null, status: 'idle' });
    expect(a.leave).toHaveBeenCalledWith('9');
  });

  it('stops with the strip for a listener who is not in the call', async () => {
    const a = api();
    const view = render(<JukeboxStrip channelId="9" meId="1" api={a} />);
    await userEvent.click(await screen.findByRole('button', { name: 'Listen along' }));
    await screen.findByTestId('jukebox-now');
    view.unmount();
    expect(a.leave).toHaveBeenCalledWith('9');
  });

  it('says why an action was refused and offers Remove only for your own tracks', async () => {
    const theirs: JukeboxState = {
      ...base,
      can_control: false,
      queue: [
        { id: '2', state: 'queued', playable: true, title: 'Mine', added_by: '1' },
        { id: '3', state: 'queued', playable: true, title: 'Theirs', added_by: '2' },
      ],
    };
    const a = {
      ...api(),
      listen: vi.fn(async () => theirs),
      voteSkip: vi.fn(async () => {
        throw new ApiError(403, 'Missing Permissions');
      }),
    } as unknown as JukeboxApi;
    render(<JukeboxStrip channelId="9" meId="1" api={a} />);
    await userEvent.click(await screen.findByRole('button', { name: 'Listen along' }));
    await userEvent.click(await screen.findByRole('button', { name: /Vote to skip/ }));
    expect((await screen.findByRole('alert')).textContent).toBe('You are not allowed to do that.');
    expect(screen.getByRole('button', { name: /Mine/ })).toBeTruthy();
    expect(screen.queryByRole('button', { name: /Theirs/ })).toBeNull();
  });

  it('votes to skip through the api', async () => {
    const a = api();
    render(<JukeboxStrip channelId="9" meId="1" api={a} />);
    await userEvent.click(await screen.findByRole('button', { name: 'Listen along' }));
    await userEvent.click(await screen.findByRole('button', { name: /Vote to skip/ }));
    expect(a.voteSkip).toHaveBeenCalledWith('9');
  });
});
