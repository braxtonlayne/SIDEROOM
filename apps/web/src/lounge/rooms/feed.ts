// The listening side of a room that outlives its card (MUS-JB-003): the real player behind `RoomPlayer`, and the
// one gateway subscription that keeps a joined member on the cursor wherever they are in the app. The card only
// keeps the rooms it shows current.
import { apiPost } from '../../api/client';
import { onDispatch } from '../../store/events';
import { followRoom, leaveRoom, type JoinDeps, type RoomPlayer } from './join';
import { ingestRoomClosed, ingestRoomUpdate, setListening, useListeningRooms } from './store';

export const ROOM_EVENT = 'LISTENING_ROOM_UPDATE';

/** Stops the watch on the queue the room put in the player. */
let unwatch: (() => void) | null = null;

function dropWatch(): void {
  unwatch?.();
  unwatch = null;
}

/**
 * The real player behind `RoomPlayer`. The player store is imported on first use, never with the lounge: it is
 * app code that must not weigh on (or be reachable from) anything but a signed-in page.
 */
export async function realPlayer(): Promise<RoomPlayer> {
  const p = await import('../../player/store');
  return {
    playTracks: (tracks, startSec) => {
      dropWatch();
      // A room plays in its own order.
      p.setShuffle(false);
      p.play(
        tracks.map((t) => ({
          id: t.id,
          title: t.title,
          artist: t.artist,
          src: t.src,
          durationSec: t.durationSec,
        })),
        0,
      );
      if (startSec > 0) p.seek(startSec);
      const mine = new Set(p.usePlayerStore.getState().queue);
      // Closing the player, or putting anything else in the queue, ends the listening: the room must not
      // take the player back at its next update.
      unwatch = p.usePlayerStore.subscribe((s, prev) => {
        if (s.queue === prev.queue) return;
        if (s.queue.length > 0 && s.queue.every((t) => mine.has(t))) return;
        dropWatch();
        setListening(null);
      });
    },
    seek: p.seek,
    stop: () => {
      dropWatch();
      p.stopAndForget();
    },
    current: () => {
      const s = p.usePlayerStore.getState();
      return {
        trackId: s.queue[s.index]?.id ?? null,
        positionSec: s.position,
        paused: s.status === 'paused',
      };
    },
  };
}

const presign = (trackId: string) =>
  apiPost<{ url: string }>(`/music/tracks/${encodeURIComponent(trackId)}/presign`, {}).then(
    (r) => r.url,
  );

export async function realDeps(): Promise<JoinDeps> {
  return { player: await realPlayer(), presign, now: () => Date.now() };
}

let following: (() => void) | null = null;

/** Start following the joined room, once per page load. Idle while no room is joined. */
export function followJoinedRoom(deps: () => Promise<JoinDeps> = realDeps): void {
  if (following) return;
  following = onDispatch((event, data) => {
    if (event !== ROOM_EVENT) return;
    const { listening } = useListeningRooms.getState();
    if (!listening) return;
    const closed = ingestRoomClosed(data);
    if (closed !== null) {
      // The room was switched off: a listener stops playing it.
      if (closed === listening) void deps().then((d) => leaveRoom(d));
      return;
    }
    const u = ingestRoomUpdate(data);
    if (!u || u.channel_id !== listening) return;
    // A failed move to the next track stops playback and says so instead of claiming "listening" (SEC-AUD-036).
    void deps().then((d) =>
      followRoom(u, d).catch(() => {
        leaveRoom(d);
        useListeningRooms.setState({ failed: u.channel_id });
      }),
    );
  });
}

/** Test hook. */
export function __stopFollowingRoom(): void {
  following?.();
  following = null;
  dropWatch();
}
