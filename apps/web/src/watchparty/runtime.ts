// The real wiring of the sync controller: the Cinema player session as the `SyncPlayer`, the HTTP API, the
// gateway dispatch seam and the signed-in account. One controller per app, like the player session.
import { useStore as useZustand } from 'zustand';
import { onDispatch } from '../store/events';
import { holdGateway } from '../store/connect';
import { useStore } from '../store/store';
import { getPlayback } from '../cinema/player/api';
import { setMiniExpandHref } from '../cinema/player/bridge';
import { playerSession, type PlayerSession } from '../cinema/player/session';
import { httpPartyApi } from './api';
import { PartyController, type PartyState, type SyncPlayer } from './controller';
import { externalHost } from './externalHost';
import { leftParty } from './leftNotice';
import type { PartyMedia } from './types';

/** The Cinema player session as a `SyncPlayer`. Position is in ms; the element is the session's own. */
export function sessionPlayer(session: PlayerSession): SyncPlayer {
  return {
    positionMs: () => session.element().currentTime * 1000,
    paused: () => session.element().paused,
    waiting: () => session.state.waiting,
    async play() {
      await session.play();
      return !session.state.needsGesture;
    },
    pause: () => session.pause(),
    seekMs: (ms) => session.seek(ms / 1000, false),
    // Straight on the element: `session.setRate` announces "1.05x" in the player feedback overlay.
    setRate: (r) => {
      session.element().playbackRate = r;
    },
    subscribe(fn) {
      return session.store.subscribe((s, prev) => {
        if (s.waiting && !prev.waiting) fn('waiting');
        else if (!s.waiting && prev.waiting) fn('playing');
        if (s.ended && !prev.ended) fn('ended');
      });
    },
  };
}

/** Which player the controller drives: the Cinema session, or the external host (PRF-UNF-001). */
let activeKind: 'cinema' | 'external' = 'cinema';

/** Routes the controller's player calls to the Cinema session or to the external stage, by the party's media. */
export function routedPlayer(session: PlayerSession): SyncPlayer {
  const cinema = sessionPlayer(session);
  const external = externalHost().player;
  const cur = () => (activeKind === 'external' ? external : cinema);
  return {
    positionMs: () => cur().positionMs(),
    paused: () => cur().paused(),
    waiting: () => cur().waiting(),
    play: () => cur().play(),
    pause: () => cur().pause(),
    seekMs: (ms) => cur().seekMs(ms),
    setRate: (r) => cur().setRate(r),
    get coarseRate() {
      return cur().coarseRate ?? false;
    },
    subscribe(fn) {
      const a = cinema.subscribe(fn);
      const b = external.subscribe(fn);
      return () => {
        a();
        b();
      };
    },
  };
}

/** Open the party's media in the session (idempotent when it is already the open item). */
export async function loadPartyMedia(
  session: PlayerSession,
  media: PartyMedia,
  startMs: number,
  autoplay: boolean,
  /** False once the viewer left or started something else: then the player is no longer the party's. */
  wanted: () => boolean = () => true,
): Promise<void> {
  if (media.kind === 'embed' || media.kind === 'direct') {
    // A link outside the catalog (PRF-UNF-001): the Cinema session steps aside; the theatre's stage loads the
    // provider frame or the media element after the viewer allowed it, and the controller drives it from there.
    if (session.state.status !== 'idle') session.pause();
    activeKind = 'external';
    externalHost().setMedia(media);
    return;
  }
  activeKind = 'cinema';
  externalHost().setMedia(null);
  if (media.live) {
    // A Live TV party (G-16): `title_id` is the TV channel. Everybody tunes it themselves and follows the
    // live edge, so there is no start offset; the player session is told it is a channel (`tv:<id>`).
    const { LIVE_MEDIA_PREFIX } = await import('../cinema/player/model');
    if (
      session.matches(`${LIVE_MEDIA_PREFIX}${media.title_id}`, null) &&
      session.state.status !== 'error'
    ) {
      session.setMode('full');
      return;
    }
    const [{ tuneChannel }, { liveInfo }] = await Promise.all([
      import('../cinema/tv/api'),
      import('../cinema/tv/LiveWatch'),
    ]);
    const grant = await tuneChannel(media.title_id);
    if (!wanted()) return;
    await session.start(liveInfo(grant), { autoplay, party: true });
    session.setMode('full');
    return;
  }
  const episode = media.episode_id !== '0' ? media.episode_id : null;
  const version = { variantId: media.variant_id };
  if (session.matches(media.title_id, episode, version) && session.state.status !== 'error') {
    session.setMode('full');
    return;
  }
  const info = await getPlayback({
    titleId: media.title_id,
    episodeId: episode,
    variantId: media.variant_id,
  });
  if (!wanted()) return;
  await session.start(info, { startAt: startMs / 1000, autoplay, party: true });
  session.setMode('full');
}

/** D-1075: starting anything that is not the party's item leaves the party, before the new item takes over. */
export function watchForOtherStarts(
  session: Pick<PlayerSession, 'onStart'>,
  c: PartyController,
): () => void {
  return session.onStart((info, opts) => {
    if (opts.party || c.isPartyItem(info)) return;
    const left = c.detach();
    if (left) leftParty.setState({ id: left });
  });
}

let controller: PartyController | null = null;

export function partyController(): PartyController {
  if (!controller) {
    const session = playerSession();
    controller = new PartyController({
      api: httpPartyApi,
      player: routedPlayer(session),
      load: (m, start, autoplay, wanted) =>
        loadPartyMedia(playerSession(), m, start, autoplay, wanted),
      now: () => Date.now(),
      me: () => useStore.getState().currentUserId ?? '',
      onDispatch: (fn) => onDispatch(fn),
      hold: holdGateway,
    });
    watchForOtherStarts(session, controller);
    // Closing the mini player (the session goes idle) while following a party means leaving it.
    session.store.subscribe((s, prev) => {
      if (prev.status !== 'idle' && s.status === 'idle' && controller?.state.status === 'active')
        void controller.close({ leave: true });
    });
    // The mini player expands back into the party instead of the plain player while a party is followed.
    controller.store.subscribe((s) => {
      if (s.status === 'opening' || s.status === 'active') leftParty.setState({ id: null });
      setMiniExpandHref(s.status === 'active' && s.party ? `/cinema/party/${s.party.id}` : null);
      if (s.status !== 'active' && s.status !== 'opening') {
        activeKind = 'cinema';
        externalHost().reset();
      }
    });
  }
  return controller;
}

/** Tests: install a controller with fake dependencies, or `null` to drop it. */
export function setPartyController(c: PartyController | null) {
  if (controller && controller !== c) void controller.close();
  controller = c;
}

export function useParty<T>(selector: (s: PartyState) => T): T {
  return useZustand(partyController().store, selector);
}
