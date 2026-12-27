import { useEffect, useState } from 'react';
import { Button } from '@sideroom/ui';
import { ApiError, apiFetch } from '../../api/client';
import { useT } from '../../i18n';
import { useStore } from '../../store';
import { onDispatch } from '../../store/events';
import { memberKey } from '../../store/reducer';
import { useVoiceMembers } from '../data';
import type { RoomUpdate } from './cursor';
import { followJoinedRoom, realDeps, ROOM_EVENT } from './feed';
import { joinRoom, leaveRoom } from './join';
import { ingestRoomClosed, ingestRoomUpdate, useListeningRooms } from './store';
import './rooms.css';

/** The voice channels already asked about on this page; after that the gateway keeps them current. */
const asked = new Set<string>();

/**
 * A room that publishes only at changes (a DJ's set, D-514) would otherwise show no card until the next one, so
 * the card reads it once, and only for a channel with somebody in it (a live DJ is in the call), so that a quiet
 * channel list asks nothing. 403 and 404 mean there is nothing to show.
 */
function loadRoom(channelId: string): void {
  if (asked.has(channelId) || useListeningRooms.getState().rooms[channelId]) return;
  asked.add(channelId);
  void apiFetch<unknown>(`/channels/${encodeURIComponent(channelId)}/listening-room`, {
    retries: 0,
  })
    .then((raw) => void ingestRoomUpdate(raw))
    .catch((e: unknown) => {
      if (!(e instanceof ApiError && (e.status === 403 || e.status === 404)))
        asked.delete(channelId);
    });
}

/** Keeps the shown rooms current from the gateway while mounted, and reads this one once it has people. */
function useRoomFeed(channelId: string, occupied: boolean) {
  useEffect(
    () =>
      onDispatch((event, data) => {
        if (event !== ROOM_EVENT) return;
        if (ingestRoomClosed(data) === null) ingestRoomUpdate(data);
      }),
    [],
  );
  useEffect(() => {
    if (occupied) loadRoom(channelId);
  }, [channelId, occupied]);
}

/** Pure view of one cursor. */
export function RoomCardView({
  room,
  listening,
  failed,
  djName,
  onJoin,
  onLeave,
}: {
  room: RoomUpdate | undefined;
  /** The live DJ's name when the member is known (D-513); the card falls back to the plain sentence. */
  djName?: string | null;
  listening: boolean;
  failed: boolean;
  onJoin: () => void;
  onLeave: () => void;
}) {
  const t = useT();
  const np = room?.now_playing ?? null;
  return (
    <section className="lng-room-card" aria-label={t('lounge.rooms.card')} data-testid="room-card">
      <p className="lng-room-desc">{t('lounge.rooms.description')}</p>
      {room?.mode === 'stream' ? (
        <p className="lng-room-note">
          {djName ? t('lounge.rooms.streamBy', { name: djName }) : t('lounge.rooms.stream')}
        </p>
      ) : (
        <>
          <h4 className="lng-room-h">{t('lounge.rooms.nowPlaying')}</h4>
          {np ? (
            <p className="lng-room-now" data-testid="room-now">
              <strong>{np.title || t('lounge.rooms.untitled')}</strong>
              <span>{np.artist || t('lounge.rooms.unknownArtist')}</span>
            </p>
          ) : (
            <p className="lng-room-note">{t('lounge.rooms.nothingPlaying')}</p>
          )}
          {room && room.next.length > 0 ? (
            <>
              <h4 className="lng-room-h">{t('lounge.rooms.nextUp')}</h4>
              <ol className="lng-room-next" data-testid="room-next">
                {room.next.map((n, i) => (
                  <li key={`${n.item_id}-${i}`}>
                    {n.title || t('lounge.rooms.untitled')} <span>{n.artist}</span>
                  </li>
                ))}
              </ol>
            </>
          ) : null}
          {room && room.skipped > 0 ? (
            <p className="lng-room-note">{t('lounge.rooms.skipped', { n: room.skipped })}</p>
          ) : null}
        </>
      )}
      {failed ? (
        <p className="lng-room-note" role="alert">
          {t('lounge.rooms.joinFailed')}
        </p>
      ) : null}
      {listening ? (
        <>
          <p className="lng-room-note" role="status">
            {t('lounge.rooms.listening')}
          </p>
          <Button onClick={onLeave}>{t('lounge.rooms.leave')}</Button>
        </>
      ) : (
        <Button onClick={onJoin} disabled={!np}>
          {t('lounge.rooms.join')}
        </Button>
      )}
    </section>
  );
}

/** The card a listening room shows under its name in the channel list. */
export function ListeningRoomCard({ channelId }: { channelId: string }) {
  const room = useListeningRooms((s) => s.rooms[channelId]);
  const listening = useListeningRooms((s) => s.listening === channelId);
  const [joinFailed, setJoinFailed] = useState(false);
  const followFailed = useListeningRooms((s) => s.failed === channelId);
  const guildId = room?.guild_id;
  const djId = room?.djId ?? null;
  const djName = useStore((s) =>
    djId && guildId
      ? (s.members[memberKey(guildId, djId)]?.nick ??
        (s.users[djId]?.global_name || s.users[djId]?.username) ??
        null)
      : null,
  );
  const occupied = useVoiceMembers(channelId).length > 0;
  useRoomFeed(channelId, occupied);
  if (!room) return null;
  return (
    <RoomCardView
      room={room}
      listening={listening}
      failed={joinFailed || followFailed}
      djName={djName}
      onJoin={() => {
        setJoinFailed(false);
        useListeningRooms.setState({ failed: null });
        followJoinedRoom();
        void realDeps()
          .then((d) => joinRoom(room, d))
          .catch(() => setJoinFailed(true));
      }}
      onLeave={() => void realDeps().then((d) => leaveRoom(d))}
    />
  );
}
