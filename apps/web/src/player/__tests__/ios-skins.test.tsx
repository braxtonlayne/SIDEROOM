/** D-1077: on iPhone and iPad the skins offer no level meter, EQ, crossfade or balance. */
import { render, screen } from '@testing-library/react';
import type { ComponentType } from 'react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { DEFAULT_PREFS, usePrefsStore } from '../../settings/user/prefs';
import { closePlayerLibrary } from '../presence';
import { CircuitSkin } from '../skins/backdrop/CircuitSkin';
import { __resetSkinExtras } from '../skins/backdrop/extras';
import { __resetStackWindows, StackSkin } from '../skins/backdrop/StackSkin';
import { StudySkin } from '../skins/backdrop/StudySkin';
import { TidepoolSkin } from '../skins/backdrop/TidepoolSkin';
import { ValveSkin } from '../skins/backdrop/ValveSkin';
import { RetroSkin } from '../skins/RetroSkin';
import { __resetPlayerStore, engineReport, play } from '../store';
import type { PlayerTrack } from '../types';

const tracks: PlayerTrack[] = [{ id: 'a', title: 'Alpha', src: '/a.mp3', durationSec: 200 }];

const IPHONE =
  'Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148';

beforeEach(() => {
  __resetPlayerStore();
  __resetSkinExtras();
  __resetStackWindows();
  usePrefsStore.setState({ prefs: DEFAULT_PREFS });
  play(tracks);
  engineReport.status('playing');
});
afterEach(() => {
  vi.restoreAllMocks();
  usePrefsStore.setState({ prefs: DEFAULT_PREFS });
  closePlayerLibrary();
});

const button = (name: string) => screen.queryByRole('button', { name });
const slider = (name: string | RegExp) => screen.queryByRole('slider', { name });

/** Each skin, and whether each of its graph-backed parts is on screen. */
const cases: [string, ComponentType, () => boolean[]][] = [
  ['retro', RetroSkin, () => [screen.queryByTestId('player-vu') !== null]],
  [
    'valve',
    ValveSkin,
    () => [
      document.querySelector('.v-vu') !== null,
      slider('1KHz band') !== null,
      slider('Balance L/R') !== null,
      button('Tone: equalizer on') !== null,
    ],
  ],
  [
    'circuit',
    CircuitSkin,
    () => [
      screen.queryByTestId('skin-spectrum') !== null,
      screen.queryByTestId('skin-meter') !== null,
      slider(/^Sub bass/) !== null,
      slider('Crossfade') !== null,
      button('EQ: equalizer on') !== null,
    ],
  ],
  [
    'stack',
    StackSkin,
    () => [
      screen.queryByTestId('skin-meter') !== null,
      screen.queryByRole('group', { name: 'Equalizer bands' }) !== null,
      button('EQ: equalizer window') !== null,
    ],
  ],
  [
    'tidepool',
    TidepoolSkin,
    () => [screen.queryByTestId('skin-meter') !== null, button('Equalizer on') !== null],
  ],
  ['study', StudySkin, () => [screen.queryByTestId('skin-meter') !== null]],
];

describe.each(cases)('%s skin', (_name, Skin, parts) => {
  it('shows its meter, EQ, crossfade and balance controls off iOS', () => {
    render(<Skin />);
    expect(parts()).not.toContain(false);
  });

  it('leaves them out on iPhone and keeps the transport', () => {
    vi.spyOn(window.navigator, 'userAgent', 'get').mockReturnValue(IPHONE);
    render(<Skin />);
    expect(parts()).not.toContain(true);
    expect(screen.getByRole('button', { name: 'Pause' })).toBeTruthy();
    expect(slider('Volume')).not.toBeNull();
  });
});
