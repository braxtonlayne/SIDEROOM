// Wave 116, group 2F: drafts do not undo newer choices, timed mutes, the ring switch, the default level, what
// left the Activity and Notifications pages, and the one-time activity notice (D-1053).
import { act, render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { resetStore, useStore } from '../../../store';
import { http, HttpResponse, server } from '../../../test/server';
import { DEFAULT_VOICE_SETTINGS, useVoiceSettings } from '../../../voice/settings';
import { ActivityNotice } from '../ActivityNotice';
import { usePrefsStore } from '../prefs';
import { openSettings, resetPrefs, signedIn } from './helpers';

const saved = () => usePrefsStore.getState().prefs;

beforeEach(() => {
  resetPrefs();
  signedIn();
  useVoiceSettings.setState({ settings: DEFAULT_VOICE_SETTINGS });
});

describe('the unsaved draft (#135)', () => {
  it('saving keeps a choice another section saved at once', async () => {
    const user = userEvent.setup();
    openSettings('appearance');
    await user.click(await screen.findByRole('button', { name: /Side Room/ }));
    // What the Voice & Video switch does: it saves without the Save changes bar.
    act(() => usePrefsStore.getState().save({ ...saved(), watchPartyCameras: false }));
    await user.click(screen.getByRole('button', { name: 'Save changes' }));
    expect(saved()).toMatchObject({ theme: 'sideroom', watchPartyCameras: false });
  });

  it('follows the account again after Save', async () => {
    const user = userEvent.setup();
    openSettings('appearance');
    await user.click(await screen.findByRole('button', { name: /Side Room/ }));
    await user.click(screen.getByRole('button', { name: 'Save changes' }));
    act(() => usePrefsStore.getState().adopt({ ...saved(), messageGap: 4 }));
    expect(screen.queryByRole('button', { name: 'Save changes' })).not.toBeInTheDocument();
  });
});

const guild = (over: Record<string, unknown>) => ({
  guild_id: '5',
  message_notifications: null,
  muted: false,
  mute_config: null,
  suppress_everyone: false,
  suppress_roles: false,
  suppress_highlights: false,
  mute_scheduled_events: false,
  mobile_push: true,
  ...over,
});

function oneServer(settings: Record<string, unknown>) {
  server.use(
    http.get('*/api/v1/users/@me/guilds', () =>
      HttpResponse.json([{ id: '5', name: 'Book Club' }]),
    ),
    http.get('*/api/v1/users/@me/guilds/5/settings', () => HttpResponse.json(guild(settings))),
  );
}

describe('Notifications', () => {
  it('shows when a timed mute ends, not "until I turn it back on" (#133)', async () => {
    oneServer({
      muted: true,
      mute_config: { end_time: '2999-01-01T12:00:00Z', selected_time_window: null },
    });
    openSettings('notifications');
    const mute = await screen.findByRole('combobox', { name: 'Mute Book Club' });
    expect(mute).toHaveTextContent(/Muted until/);
  });

  it('shows a mute that has ended as not muted (#133)', async () => {
    oneServer({
      muted: true,
      mute_config: { end_time: '2001-01-01T12:00:00Z', selected_time_window: null },
    });
    openSettings('notifications');
    const mute = await screen.findByRole('combobox', { name: 'Mute Book Club' });
    expect(mute).not.toHaveTextContent(/Muted until|Until I turn it back on/);
  });

  it('the call sound switch is the ring setting the ringer reads (#134)', async () => {
    oneServer({});
    const user = userEvent.setup();
    openSettings('notifications');
    await user.click(await screen.findByRole('switch', { name: 'Incoming call sound' }));
    expect(useVoiceSettings.getState().settings.soundRing).toBe(false);
  });

  it('shows "follow each server" when nothing is chosen, and can go back to it (#224)', async () => {
    oneServer({});
    const sent: unknown[] = [];
    server.use(
      http.get('*/api/v1/users/@me/notification-defaults', () =>
        HttpResponse.json({ message_notifications: null }),
      ),
      http.patch('*/api/v1/users/@me/notification-defaults', async ({ request }) => {
        const body = (await request.json()) as { message_notifications: number | null };
        sent.push(body);
        return HttpResponse.json(body);
      }),
    );
    const user = userEvent.setup();
    openSettings('notifications');
    const follow = await screen.findByRole('radio', { name: 'Follow each server' });
    expect(follow).toBeChecked();
    await user.click(screen.getByRole('radio', { name: 'All messages' }));
    await user.click(follow);
    await waitFor(() =>
      expect(sent).toEqual([{ message_notifications: 0 }, { message_notifications: null }]),
    );
  });

  it('no longer says push is not delivered (#225)', async () => {
    oneServer({});
    openSettings('notifications');
    expect(await screen.findByText(/notifications can go to your phone/)).toBeInTheDocument();
    expect(screen.queryByText(/doesn.t deliver Web Push/)).toBeNull();
    expect(screen.queryByRole('combobox', { name: /after being inactive/ })).toBeNull();
  });
});

describe('Activity Privacy (#131, #132, #223)', () => {
  it('drops the switches that did nothing and the note that denied sharing', async () => {
    openSettings('activity');
    expect(
      await screen.findByRole('switch', { name: /^Pause sharing what I watch and read/ }),
    ).toBeInTheDocument();
    expect(screen.queryByRole('switch', { name: /as my status|detected activities/ })).toBeNull();
    expect(screen.queryByRole('switch', { name: /live TV/ })).toBeNull();
    expect(screen.queryByText(/Nothing publishes your activity/)).toBeNull();
  });
});

describe('the activity notice (D-1053)', () => {
  function account(activity: Record<string, unknown>) {
    const patches: unknown[] = [];
    resetStore();
    server.use(
      http.get('*/api/v1/users/@me/settings', () =>
        HttpResponse.json({ version: 1, settings: { activity } }),
      ),
      http.patch('*/api/v1/users/@me/settings', async ({ request }) => {
        const body = (await request.json()) as { settings: { activity: object } };
        patches.push(body.settings);
        return HttpResponse.json({
          version: 2,
          settings: { activity: { ...activity, ...body.settings.activity } },
        });
      }),
    );
    return patches;
  }

  it('turns sharing off and records the answer on the account', async () => {
    const patches = account({});
    const user = userEvent.setup();
    render(<ActivityNotice />);
    await user.click(await screen.findByRole('button', { name: 'Turn off' }));
    await waitFor(() => expect(screen.queryByRole('button', { name: 'Turn off' })).toBeNull());
    expect(patches).toEqual([
      { activity: { share_cinema: false, share_library: false, notice_seen: true } },
    ]);
  });

  it('keeping only records the answer', async () => {
    const patches = account({});
    const user = userEvent.setup();
    render(<ActivityNotice />);
    await user.click(await screen.findByRole('button', { name: 'Keep sharing' }));
    await waitFor(() => expect(screen.queryByRole('button', { name: 'Keep sharing' })).toBeNull());
    expect(patches).toEqual([{ activity: { notice_seen: true } }]);
  });

  it('does not appear again once the account has answered', async () => {
    account({ notice_seen: true });
    render(<ActivityNotice />);
    await waitFor(() => expect(useStore.getState().userSettings).toBeTruthy());
    expect(screen.queryByRole('button', { name: 'Keep sharing' })).toBeNull();
  });
});
