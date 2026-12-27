// ARC-GST-002 (wave 43, D-397): the member side of a guest link. The member who made the link seats themselves in the
// lobby (the guest socket accepts a member of the Activity by session cookie) and bridges two worlds that must never
// meet any other way: the room's end-to-end encrypted data channel (members) and the lobby's game-key sealed lane
// (guests). Only the game's own data crosses; nothing of the call, the channel or the server does (the relay is
// unkeyed and the guest socket cannot name another topic).
//
//   room -> lobby   a member's game message, wrapped with their user id (`encodeRelayed`)
//   lobby -> room   a guest's game message, wrapped with its guest id (`wrapForRoom`) so every member's client can
//                   tell it from a member's, and handed to this member's own frame directly
//   control         the game's host id, so guests can tell which messages are the host's (`encodeSys`)
//
// One bridge per instance per browser tab. Its key lives in this tab's sessionStorage only.
import type { Participant } from '@sideroom/embedded-app-sdk';
import type { ActivityDataBridge } from './host';
import {
  decodeLobby,
  encodeRelayed,
  encodeSys,
  unwrapFromRoom,
  wrapForRoom,
} from '../public/guest-play/envelope';
import { guestSocketUrl, openLobby, type Lobby } from '../public/guest-play/session';
import { importGameKey } from '../public/guest-play/seal';

export interface BridgeOptions {
  instanceId: string;
  lobbyToken: string;
  gameKey: string;
  /** The user id the game knows as its host when the bridge starts (`hostOf(instance)`). */
  hostId: string;
  /** This member's own user id (their frame's messages go to the lobby under it). */
  selfId: string;
  room: ActivityDataBridge;
  /** The relay refused the link for good (revoked, expired, the Activity ended). */
  onGone?: () => void;
  /** Test seam. */
  open?: typeof openLobby;
}

type GuestListener = (instance: string, from: string, bytes: Uint8Array) => void;

/** Close codes that mean the link no longer works; anything else is a lost connection worth another try. */
const LINK_GONE = new Set([4401, 4403, 4410]);
/** Waits before the next try after a lost connection; the last one repeats. */
const RETRY_MS = [1000, 2000, 5000, 10_000, 30_000];
/** The only ids a relayed guest message may claim. */
const GUEST_ID = /^g\d+$/;

/** Who is in each instance's lobby as a guest, by callsign; the game's participant list adds them (D-397). */
const guestRoster = new Map<string, Participant[]>();
const rosterListeners = new Set<(instance: string) => void>();

export const guestParticipants = (instanceId: string): Participant[] =>
  guestRoster.get(instanceId) ?? [];

export function onGuestRoster(cb: (instance: string) => void): () => void {
  rosterListeners.add(cb);
  return () => rosterListeners.delete(cb);
}

const setRoster = (instance: string, list: Participant[]) => {
  if (list.length === 0) guestRoster.delete(instance);
  else guestRoster.set(instance, list);
  for (const l of [...rosterListeners]) l(instance);
};

/** Frames listening for guest messages, whenever a bridge starts (a frame subscribes before the link exists). */
const guestListeners = new Set<GuestListener>();

export class GuestBridge {
  private lobby: Lobby | null = null;
  private offRoom: (() => void) | null = null;
  private retry: ReturnType<typeof setTimeout> | undefined;
  private failures = 0;
  private stopped = false;
  /** The host the guests are told about (D-388: it moves when the host leaves a `host_handoff` game). */
  private hostId: string;
  readonly instanceId: string;
  readonly lobbyToken: string;

  constructor(private readonly o: BridgeOptions) {
    this.instanceId = o.instanceId;
    this.lobbyToken = o.lobbyToken;
    this.hostId = o.hostId;
  }

  /** Seat in the lobby and start relaying. A lost connection is opened again until `stop`. */
  async start(): Promise<void> {
    const key = await importGameKey(this.o.gameKey);
    if (this.stopped) return;
    // room -> lobby. A message that is itself a relayed guest message is not sent back to the lobby.
    this.offRoom = this.o.room.onMessage((inst, sender, bytes) => {
      if (inst !== this.o.instanceId || unwrapFromRoom(bytes)) return;
      void this.lobby?.publish(encodeRelayed(sender, bytes));
    });
    this.connect(key);
  }

  private connect(key: CryptoKey): void {
    const lobby = (this.o.open ?? openLobby)({
      url: guestSocketUrl(),
      hello: { lobby_token: this.o.lobbyToken },
      lobbyToken: this.o.lobbyToken,
      key,
    });
    this.lobby = lobby;
    lobby.onEnd((code) => this.ended(key, lobby, code));
    // lobby -> room. Only guests' own data; a member seat's payload is never re-broadcast.
    lobby.onMessage((m) => {
      if (m.role !== 'guest') return;
      const d = decodeLobby(m.seat, m.role, m.bytes);
      if (!d || d.kind !== 'data') return;
      for (const l of [...guestListeners]) l(this.o.instanceId, d.from, d.bytes);
      void this.o.room.send(this.o.instanceId, wrapForRoom(d.from, d.bytes));
    });
    void lobby.seated.then(
      () => this.seated(lobby),
      () => undefined, // `onEnd` hears of it too
    );
  }

  private seated(lobby: Lobby): void {
    if (this.stopped || this.lobby !== lobby) return;
    this.failures = 0;
    const roster = () =>
      setRoster(
        this.o.instanceId,
        lobby
          .peers()
          .filter((p) => p.role === 'guest')
          .map((p) => ({
            id: `g${p.seat}`,
            username: p.callsign,
            global_name: p.callsign,
            avatar: null,
            bot: false,
          })),
      );
    const announce = () => void lobby.publish(encodeSys({ host: this.hostId }));
    this.announceHost = announce;
    announce();
    // A guest who sits down later learns the host too.
    let known = new Set(lobby.peers().map((p) => p.seat));
    roster();
    lobby.onPeers(() => {
      roster();
      const now = lobby.peers();
      if (now.some((p) => !known.has(p.seat) && p.role === 'guest')) announce();
      known = new Set(now.map((p) => p.seat));
    });
  }

  private ended(key: CryptoKey, lobby: Lobby, code: number): void {
    if (this.stopped || this.lobby !== lobby) return;
    this.lobby = null;
    this.announceHost = null;
    setRoster(this.o.instanceId, []);
    if (LINK_GONE.has(code)) {
      stopBridge(this.instanceId);
      this.o.onGone?.();
      return;
    }
    const wait = RETRY_MS[Math.min(this.failures, RETRY_MS.length - 1)];
    this.failures += 1;
    this.retry = setTimeout(() => this.connect(key), wait);
  }

  private announceHost: (() => void) | null = null;

  /** D-388: the instance's host moved; tell the guests, whose games then send inputs to the new host. */
  setHost(hostId: string): void {
    if (!hostId || hostId === this.hostId) return;
    this.hostId = hostId;
    this.announceHost?.();
  }

  /** This member's own frame sent `bytes`: guests get them too. */
  fromLocal(bytes: Uint8Array): void {
    void this.lobby?.publish(encodeRelayed(this.o.selfId, bytes));
  }

  stop(): void {
    this.stopped = true;
    clearTimeout(this.retry);
    this.offRoom?.();
    this.offRoom = null;
    this.lobby?.close();
    this.lobby = null;
    setRoster(this.o.instanceId, []);
  }
}

// ---- the bridges of this tab ------------------------------------------------------------------------------------

const bridges = new Map<string, GuestBridge>();

export const bridgeFor = (instanceId: string): GuestBridge | undefined => bridges.get(instanceId);

export function startBridge(o: BridgeOptions): GuestBridge {
  bridges.get(o.instanceId)?.stop();
  const b = new GuestBridge(o);
  bridges.set(o.instanceId, b);
  void b.start().catch(() => {
    // The game key could not be read: nothing to bridge.
    if (bridges.get(o.instanceId) === b) bridges.delete(o.instanceId);
    b.stop();
  });
  return b;
}

export function stopBridge(instanceId: string): void {
  bridges.get(instanceId)?.stop();
  bridges.delete(instanceId);
}

/**
 * The data bridge an Activity frame gets: the room's channel, plus, when this member bridges a guest link, the guest
 * messages (already tagged `g<seat>`) and their own sends going to the guests. Messages from other members' bridges
 * (a guest's, wrapped for the room) are unwrapped here so every member's game sees the guest under its id.
 * `linkCreators` names the members who made the instance's working links (none when the game takes no guests):
 * only they bridge, so a wrapper from anybody else, or one claiming a member's id, stays that sender's data.
 */
export function guestAwareData(
  room: ActivityDataBridge,
  linkCreators: (instance: string) => readonly string[],
): ActivityDataBridge {
  return {
    join: (i) => room.join(i),
    leave: (i) => room.leave(i),
    async send(instance, bytes) {
      const sent = await room.send(instance, bytes);
      bridgeFor(instance)?.fromLocal(bytes);
      return sent;
    },
    onMessage(cb) {
      const offRoom = room.onMessage((inst, sender, bytes) => {
        const wrapped = unwrapFromRoom(bytes);
        if (wrapped && GUEST_ID.test(wrapped.from) && linkCreators(inst).includes(sender))
          cb(inst, wrapped.from, wrapped.bytes);
        else cb(inst, sender, bytes);
      });
      // This member's own bridge hands their frame the guests' messages directly (the room never echoes to the sender).
      guestListeners.add(cb);
      return () => {
        offRoom();
        guestListeners.delete(cb);
      };
    },
  };
}
