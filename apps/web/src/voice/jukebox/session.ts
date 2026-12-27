// The one jukebox of this tab: its `<audio>` element and controller live here, not in the strip, so the music
// (and a DJ's published track) goes on while the member looks at another channel. It is tied to the call: leaving
// the call of the channel being listened to stops it. Listening without being in that call ends with the strip,
// which is then the only place to stop it from. This module is part of the jukebox chunk.
import { useClientFlags } from '../../moderation/reports';
import { useVoiceSession, type VoiceSession } from '../session';
import { JukeboxController } from './controller';
import { browserMusicSink } from './musicSink';
import type { JukeboxApi } from './types';

interface Live {
  api: JukeboxApi;
  controller: JukeboxController;
  dispose(): void;
}

let live: Live | null = null;

const inCall = (s: VoiceSession, channelId: string) =>
  s.channelId === channelId && s.status !== 'idle' && s.status !== 'error';

function create(api: JukeboxApi): Live {
  const audio = document.createElement('audio');
  audio.className = 'jb-audio';
  audio.preload = 'auto';
  audio.setAttribute('data-testid', 'jukebox-audio');
  document.body.appendChild(audio);
  const music = browserMusicSink(audio);
  const controller = new JukeboxController({ api, audio, music });
  audio.addEventListener('ended', controller.onElementEnded);
  const offVoice = useVoiceSession.subscribe((s, prev) => {
    const ch = controller.channel;
    if (ch && inCall(prev, ch) && !inCall(s, ch)) void controller.leave();
  });
  // The jukebox switch (lounge.jukebox): turned off, the strip goes and so does the sound.
  const offFlags = useClientFlags.subscribe((s) => {
    if (controller.channel && s.flags['lounge.jukebox'] === false) void controller.leave();
  });
  return {
    api,
    controller,
    dispose() {
      offVoice();
      offFlags();
      audio.removeEventListener('ended', controller.onElementEnded);
      controller.dispose();
      music.dispose();
      audio.remove();
    },
  };
}

export function jukeboxController(api: JukeboxApi): JukeboxController {
  if (live?.api !== api) {
    live?.dispose();
    live = create(api);
  }
  return live.controller;
}

/** The strip of `channelId` went away: keep playing only if the member is in that channel's call. */
export function releaseJukebox(controller: JukeboxController, channelId: string): void {
  if (controller.channel === channelId && !inCall(useVoiceSession.getState(), channelId))
    void controller.leave();
}
