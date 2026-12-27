-- 3130 (p116, D-1101): a moderator's server mute or deafen is kept on the membership, so it applies on every
-- join and ends only when a moderator lifts it or the member leaves the server (the row goes with them).
ALTER TABLE guild_members ADD COLUMN voice_mute BOOLEAN NOT NULL DEFAULT FALSE;
ALTER TABLE guild_members ADD COLUMN voice_deaf BOOLEAN NOT NULL DEFAULT FALSE;
