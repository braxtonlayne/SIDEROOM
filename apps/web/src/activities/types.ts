// Wire types of the Activities routes (docs/11 section 3). Ids are strings.
export interface ActivityParticipant {
  user_id: string;
  joined_at_ms: number;
}

export interface ActivityInstance {
  id: string;
  application_id: string;
  application_name: string;
  guild_id: string;
  channel_id: string;
  /** `voice` or `text`. */
  channel_type: 'voice' | 'text';
  /** A development build (live entry URL), only for the owner and testers. */
  development: boolean;
  started_by: string;
  /** The host now (D-388): the starter, or the longest-connected member after the starter left a `host_handoff` game. */
  host_id?: string;
  created_at_ms: number;
  participants: ActivityParticipant[];
  /** What the reviewed bundle may use (`sideroom.json`); `datachannel` enables `sdk.state` / `sdk.input`. */
  capabilities?: string[];
  /** Who made the working guest links, one entry per link (D-1090). */
  guest_link_creators?: string[];
}

export interface ShelfItem {
  application_id: string;
  name: string;
  description: string;
  /** A development build only the owner and testers see. */
  development: boolean;
}

export interface Shelf {
  /** `[activities] enabled` on the server. */
  enabled: boolean;
  items: ShelfItem[];
}

export interface ChannelActivity {
  enabled: boolean;
  instance: ActivityInstance | null;
}

/** `SR_ACTIVITY_INSTANCE_UPDATE`: the running instance of a channel, or `null` once it ended. */
export interface InstanceUpdateEvent {
  channel_id: string;
  instance: ActivityInstance | null;
}

/** The instance's host now (D-388): `host_id`, or the starter for a server that does not send it. */
export const hostOf = (inst: ActivityInstance): string => inst.host_id ?? inst.started_by;

/**
 * One of the Arcade's "Active lobbies" (ARC-LOB-001, D-483, D-484): a running Activity the member could join now.
 * Names and a count only: never who plays.
 */
export interface Lobby {
  instance_id: string;
  application_id: string;
  application_name: string;
  guild_id: string;
  guild_name: string;
  channel_id: string;
  channel_name: string;
  /** `voice` or `text`. */
  channel_type: 'voice' | 'text';
  development: boolean;
  /** Members playing now; guests are never counted (D-397). */
  player_count: number;
  created_at_ms: number;
  /** The member is in it already (the card says Return). */
  joined: boolean;
}

/** `GET /users/@me/activity-lobbies` (D-485). */
export interface Lobbies {
  /** `[activities] enabled` on the server. */
  enabled: boolean;
  items: Lobby[];
}
