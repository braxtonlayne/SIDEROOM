//! D-1056: a session holds only the channels its member can see. After an event that can change that, the
//! channels each session was sent are compared with what its member may see now: a lost one is taken away
//! with `CHANNEL_DELETE` (threads with `THREAD_DELETE`), a gained one arrives as `CHANNEL_CREATE`.

use std::collections::HashSet;
use std::sync::Arc;

use serde_json::{Value, json};
use sr_core::{ChannelId, GuildId, UserId};
use sr_events::DomainEvent;

use crate::hub::Gateway;
use crate::session::{Sent, Session};

/// `type` of a category channel.
const CATEGORY: u64 = 4;

/// Whose channel list `ev` may change: `None` nobody's, `Some(None)` anyone in the guild,
/// `Some(Some(user))` that member's alone.
pub(crate) fn scope(ev: &DomainEvent) -> Option<Option<UserId>> {
    match ev {
        DomainEvent::ChannelCreated { .. }
        | DomainEvent::ChannelUpdated { .. }
        | DomainEvent::ChannelDeleted { .. }
        | DomainEvent::RoleUpdated { .. }
        | DomainEvent::RoleDeleted { .. }
        | DomainEvent::GuildUpdated { .. } => Some(None),
        DomainEvent::MemberUpdated { user, .. } => Some(Some(*user)),
        _ => None,
    }
}

impl Gateway {
    /// Bring the channel lists of the sessions of `guild` (of `only`, when set) in line with their members'
    /// access. Runs on the guild's pump, so it is ordered with the guild's other dispatches.
    pub(crate) async fn sync_channels(&self, guild: GuildId, only: Option<UserId>) {
        let targets = self
            .guild_sessions(guild)
            .into_iter()
            .filter(|s| only.is_none_or(|u| u == s.user))
            .collect();
        self.sync_sessions(guild, targets).await;
    }

    /// After lost events: the sessions of `guild` that no resync repairs (D-646), bots and detached ones.
    pub(crate) async fn sync_unrepaired_channels(&self, guild: GuildId) {
        let targets = self
            .guild_sessions(guild)
            .into_iter()
            .filter(|s| s.bot || !s.is_attached())
            .collect();
        self.sync_sessions(guild, targets).await;
    }

    async fn sync_sessions(&self, guild: GuildId, targets: Vec<Arc<Session>>) {
        let targets: Vec<Arc<Session>> = targets
            .into_iter()
            .filter(|s| s.wants("CHANNEL_CREATE") && s.sent(guild).is_some())
            .collect();
        if targets.is_empty() {
            return;
        }
        let users: Vec<UserId> = targets
            .iter()
            .map(|s| s.user)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let Some(now) = self.inner.dir.channel_views(guild, &users).await else {
            return;
        };
        for s in targets {
            // Read again: the session may have left the guild during the lookup.
            let (Some(view), Some(sent)) = (now.views.get(&s.user), s.sent(guild)) else {
                continue;
            };
            revoke(&s, guild, &sent, &view.allowed);
            let mut gained: Vec<(ChannelId, &Value)> = view
                .listed
                .iter()
                .filter(|id| !sent.channels.contains_key(&id.get()))
                .filter_map(|id| now.channels.get(id).map(|c| (*id, c)))
                .collect();
            if gained.is_empty() {
                continue;
            }
            // Categories first, so a client never places a channel under one it does not have yet.
            gained.sort_by_key(|(id, c)| {
                (
                    c["type"].as_u64() != Some(CATEGORY),
                    c["position"].as_i64(),
                    id.get(),
                )
            });
            for (id, channel) in gained {
                self.grant(&s, guild, id, channel.clone()).await;
            }
            if s.wants("THREAD_LIST_SYNC")
                && let Some(sync) = self.inner.dir.thread_list_sync(s.user, guild).await
            {
                s.deliver("THREAD_LIST_SYNC", sync);
            }
        }
    }

    /// `CHANNEL_CREATE` for a channel a member gained, with what `GUILD_CREATE` would have said about it:
    /// the bridge banner, the voice status and who is connected.
    async fn grant(&self, s: &Arc<Session>, guild: GuildId, id: ChannelId, mut channel: Value) {
        if channel.get("sr_bridge").is_none()
            && let Some(state) = self.inner.dir.channel_bridge_state(id).await
            && let Some(o) = channel.as_object_mut()
        {
            o.insert("sr_bridge".into(), state);
        }
        let (status, voice) = {
            let st = self.st();
            (
                st.vx.statuses.get(&id).map(|v| v.text.clone()),
                st.voice
                    .values()
                    .filter(|v| v.guild_id == Some(guild) && v.channel_id == id)
                    .cloned()
                    .collect::<Vec<_>>(),
            )
        };
        if let (Some(text), Some(o)) = (status, channel.as_object_mut()) {
            o.insert("status".into(), Value::String(text));
        }
        s.deliver("CHANNEL_CREATE", channel);
        if !s.wants("VOICE_STATE_UPDATE") {
            return;
        }
        for state in voice {
            let member = self.inner.dir.member_payload(guild, state.user_id).await;
            s.deliver("VOICE_STATE_UPDATE", state.to_json(true, member));
        }
    }
}

/// Take away everything `sent` holds that `allowed` does not. The bodies are minimal: no name, topic or
/// overwrite of a channel the member can no longer see.
fn revoke(s: &Session, guild: GuildId, sent: &Sent, allowed: &HashSet<ChannelId>) {
    let lost = |id: u64| !allowed.contains(&ChannelId::new(id));
    let mut threads: Vec<_> = sent.threads.iter().filter(|(id, _)| lost(**id)).collect();
    threads.sort_by_key(|(id, _)| **id);
    for (id, (parent, kind)) in threads {
        s.deliver(
            "THREAD_DELETE",
            json!({
                "id": id.to_string(), "guild_id": guild, "type": kind,
                "parent_id": parent.map(|p| p.to_string()),
            }),
        );
    }
    let mut channels: Vec<_> = sent.channels.iter().filter(|(id, _)| lost(**id)).collect();
    channels.sort_by_key(|(id, _)| **id);
    for (id, kind) in channels {
        s.deliver(
            "CHANNEL_DELETE",
            json!({
                "id": id.to_string(), "guild_id": guild, "type": kind,
                "name": "", "position": 0, "permission_overwrites": [],
            }),
        );
    }
}
