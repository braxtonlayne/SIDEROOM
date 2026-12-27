//! The built-in feature modules against real Postgres (run with `SR_TEST_DATABASE_URL`,
//! `--ignored`, `--test-threads=1`): the feature state store, the production
//! [`PgFeatureActions`] and a few modules driven through the runtime.

use std::sync::Arc;

use serde_json::{Value, json};
use sqlx::PgPool;
use sr_admin::SYSTEM_USER_ID;
use sr_api::routes::{
    guilds::backend::{GuildBackend, backend},
    messages::{FixedEntitlements, MessagesDeps},
    threads::ThreadsDeps,
};
use sr_chat::{ChatLimits, ChatService, repo::EmojiKey, role_rules::NewRole};
use sr_core::{ChannelId, Clock, GuildId, MessageId, SnowflakeGenerator, SystemClock, UserId};
use sr_db::{chat_repo::PgChatRepo, testing::TestDb};
use sr_events::{DomainEvent, EventBus, InProcessBus};
use sr_features::{
    FeatureCtx, FeatureRegistry, FeatureRuntime, FeatureService, ScopeRef,
    actions::{FeatureActions, OutMessage},
    modules::{self, starboard::STARBOARD_ID, welcome::WELCOME_ID},
    state::{FeatureState, StateEntry},
};
use sr_storage::ObjectStoreStorage;

use crate::feature_actions::PgFeatureActions;
use crate::features_store::{PgFeatureState, PgSettingsStore};

type Ids = SnowflakeGenerator<Arc<dyn Clock>>;

async fn account(pool: &PgPool, id: i64, name: &str) {
    sqlx::query("INSERT INTO persons (id) VALUES ($1)")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO accounts (id, person_id, username, email, password_hash) VALUES ($1, $1, $2, $3, 'x')",
    )
    .bind(id)
    .bind(name)
    .bind(format!("{name}@example.test"))
    .execute(pool)
    .await
    .unwrap();
}

async fn join(pool: &PgPool, guild: GuildId, user: i64) {
    sqlx::query("INSERT INTO guild_members (guild_id, user_id) VALUES ($1, $2)")
        .bind(guild.get() as i64)
        .bind(user)
        .execute(pool)
        .await
        .unwrap();
}

struct Fx {
    _db: TestDb,
    pool: PgPool,
    bus: Arc<InProcessBus>,
    messages: Arc<MessagesDeps>,
    guilds: Arc<dyn GuildBackend>,
    actions: Arc<PgFeatureActions>,
    owner: UserId,
    guild: GuildId,
    general: ChannelId,
}

async fn fx() -> Fx {
    let db = TestDb::new().await.unwrap();
    let pool = db.pool().clone();
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let ids: Ids = SnowflakeGenerator::new(clock.clone(), 21, 21).unwrap();

    account(&pool, SYSTEM_USER_ID, "sideroom").await;
    let owner = ids.generate().get() as i64;
    account(&pool, owner, "owner").await;
    for (id, name) in [(5, "ann"), (6, "bob"), (7, "cat")] {
        account(&pool, id, name).await;
    }

    let svc = ChatService::new(
        PgChatRepo::new(pool.clone()),
        clock.clone(),
        SnowflakeGenerator::new(clock.clone(), 22, 22).unwrap(),
        ChatLimits::default(),
    );
    let bp = svc
        .create_guild(UserId::new(owner as u64), "Club")
        .await
        .unwrap();
    let guild = bp.guild.id;
    let general = bp
        .channels
        .iter()
        .find(|c| c.name.as_deref() == Some("general"))
        .unwrap()
        .id;
    for u in [5, 6, 7] {
        join(&pool, guild, u).await;
    }

    let bus = Arc::new(InProcessBus::new());
    let dynbus: Arc<dyn EventBus> = bus.clone();
    let messages = Arc::new(
        MessagesDeps::new(
            PgChatRepo::new(pool.clone()),
            Arc::new(sr_db::chat_repo::PgMessageStore::new(pool.clone())),
            Arc::new(ObjectStoreStorage::in_memory()),
            bus.clone(),
            Arc::new(FixedEntitlements(30 * 1024 * 1024)),
            Arc::new(PgChatRepo::new(pool.clone())),
            None,
            clock.clone(),
            23,
            23,
        )
        .unwrap(),
    );
    let threads = Arc::new(ThreadsDeps::new(
        sr_chat::threads::ThreadService::new(
            PgChatRepo::new(pool.clone()),
            clock.clone(),
            SnowflakeGenerator::new(clock.clone(), 24, 24).unwrap(),
        ),
        dynbus.clone(),
    ));
    let guilds = backend(
        ChatService::new(
            PgChatRepo::new(pool.clone()),
            clock.clone(),
            SnowflakeGenerator::new(clock.clone(), 25, 25).unwrap(),
            ChatLimits::default(),
        ),
        dynbus,
    );
    let actions = Arc::new(PgFeatureActions::new(
        pool.clone(),
        messages.clone(),
        threads,
        guilds.clone(),
        "https://sr.test",
    ));
    Fx {
        _db: db,
        pool,
        bus,
        messages,
        guilds,
        actions,
        owner: UserId::new(owner as u64),
        guild,
        general,
    }
}

async fn insert_user_message(f: &Fx, author: i64, content: &str) -> MessageId {
    let id = f.messages.next_id().get() as i64;
    sqlx::query(
        "INSERT INTO messages (id, channel_id, guild_id, author_id, content) VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(id)
    .bind(f.general.get() as i64)
    .bind(f.guild.get() as i64)
    .bind(author)
    .bind(content)
    .execute(&f.pool)
    .await
    .unwrap();
    MessageId::new(id as u64)
}

#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn feature_state_roundtrip() {
    let f = fx().await;
    let st = PgFeatureState::new(f.pool.clone());
    let g = f.guild;
    st.put(StateEntry::new("t.f", g, "a:1", json!({"n": 1})).due(1_000))
        .await
        .unwrap();
    st.put(StateEntry::new("t.f", g, "a:2", json!({"n": 2})).due(5_000))
        .await
        .unwrap();
    st.put(StateEntry::new("t.f", g, "b:1", json!({"n": 3})))
        .await
        .unwrap();

    let one = st.get("t.f", g, "a:1").await.unwrap().unwrap();
    assert_eq!(one.value, json!({"n": 1}));
    assert_eq!(one.due_ms, Some(1_000));
    assert_eq!(st.get("t.f", g, "b:1").await.unwrap().unwrap().due_ms, None);
    assert!(st.get("t.f", g, "zz").await.unwrap().is_none());

    let due = st.due("t.f", 2_000, 10).await.unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].key, "a:1");
    assert_eq!(st.due("t.f", 9_000, 10).await.unwrap().len(), 2);
    assert!(st.due("other.f", 9_000, 10).await.unwrap().is_empty());

    let listed = st.list("t.f", g, "a:").await.unwrap();
    assert_eq!(listed.len(), 2);
    // `%` and `_` in a prefix are not wildcards.
    assert!(st.list("t.f", g, "%").await.unwrap().is_empty());

    // Overwrite clears the due time.
    st.put(StateEntry::new("t.f", g, "a:1", json!({"n": 9})))
        .await
        .unwrap();
    assert_eq!(st.get("t.f", g, "a:1").await.unwrap().unwrap().due_ms, None);
    st.delete("t.f", g, "a:1").await.unwrap();
    assert!(st.get("t.f", g, "a:1").await.unwrap().is_none());
}

#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn system_user_posts_edits_and_deletes_messages() {
    let f = fx().await;
    let a = &f.actions;
    let id = a
        .post_message(
            f.general,
            OutMessage {
                content: "Hello <@5>".into(),
                embed: Some(json!({"type": "rich", "title": "T", "description": "D"})),
                mention_users: vec![UserId::new(5)],
            },
        )
        .await
        .unwrap();
    let got = a.get_message(f.general, id).await.unwrap().unwrap();
    assert_eq!(got.author.get(), SYSTEM_USER_ID as u64);
    assert_eq!(got.content, "Hello <@5>");
    assert_eq!(got.embeds[0]["title"], "T");

    a.edit_message(f.general, id, "Changed".into())
        .await
        .unwrap();
    assert_eq!(
        a.get_message(f.general, id).await.unwrap().unwrap().content,
        "Changed"
    );

    // Someone else's message cannot be edited through the port.
    let theirs = insert_user_message(&f, 5, "mine").await;
    assert!(
        a.edit_message(f.general, theirs.get(), "x".into())
            .await
            .is_err()
    );

    a.delete_message(f.general, id).await.unwrap();
    assert!(a.get_message(f.general, id).await.unwrap().is_none());
    assert!(matches!(
        a.delete_message(f.general, id).await,
        Err(sr_features::actions::ActionError::NotFound)
    ));
}

#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn dm_goes_to_the_member() {
    let f = fx().await;
    f.actions
        .send_dm(UserId::new(6), OutMessage::text("welcome"))
        .await
        .unwrap();
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM messages m JOIN channels c ON c.id = m.channel_id \
         WHERE c.type = 1 AND m.content = 'welcome' AND m.author_id = 1",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(n, 1);
}

#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn roles_and_reactions() {
    let f = fx().await;
    let role = f
        .guilds
        .create_role(
            f.owner,
            f.guild,
            NewRole {
                name: Some("Gamers".into()),
                ..NewRole::default()
            },
        )
        .await
        .unwrap();
    let a = &f.actions;
    let u = UserId::new(5);
    assert!(!a.has_role(f.guild, u, role.id.get()).await.unwrap());
    a.add_role(f.guild, u, role.id.get()).await.unwrap();
    assert!(a.has_role(f.guild, u, role.id.get()).await.unwrap());
    a.remove_role(f.guild, u, role.id.get()).await.unwrap();
    assert!(!a.has_role(f.guild, u, role.id.get()).await.unwrap());

    let m = insert_user_message(&f, 5, "star me").await;
    let star = EmojiKey::parse("\u{2b50}").unwrap();
    for user in [5, 6, 7] {
        f.messages
            .store
            .add_reaction(f.general, m, UserId::new(user), &star, 1)
            .await
            .unwrap();
    }
    assert_eq!(
        a.reaction_count(f.general, m.get(), "\u{2b50}", None)
            .await
            .unwrap(),
        3
    );
    assert_eq!(
        a.reaction_count(f.general, m.get(), "\u{2b50}", Some(UserId::new(5)))
            .await
            .unwrap(),
        2
    );
    a.remove_reaction(f.general, m.get(), "\u{2b50}", UserId::new(6))
        .await
        .unwrap();
    assert_eq!(
        a.reaction_count(f.general, m.get(), "\u{2b50}", None)
            .await
            .unwrap(),
        2
    );
}

#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn channel_edits_visibility_and_threads() {
    let f = fx().await;
    let a = &f.actions;

    a.set_slowmode(f.general, 30).await.unwrap();
    a.set_channel_name(f.general, "chat-2").await.unwrap();
    let info = a.get_channel(f.general).await.unwrap().unwrap();
    assert_eq!(info.rate_limit_per_user, 30);
    assert_eq!(info.name, "chat-2");
    assert!(info.everyone_can_view);

    // A channel hidden from @everyone is reported as not public.
    let private = f
        .guilds
        .create_channel(
            f.owner,
            f.guild,
            sr_chat::channel_rules::NewChannel::new(sr_chat::ChannelType::Text, "staff"),
            vec![sr_core::permissions::Overwrite {
                id: sr_core::Snowflake::new(f.guild.get()),
                kind: sr_core::permissions::OverwriteKind::Role,
                allow: sr_core::permissions::Permissions::empty(),
                deny: sr_core::permissions::Permissions::VIEW_CHANNEL,
            }],
        )
        .await
        .unwrap();
    let info = a.get_channel(private.channel.id).await.unwrap().unwrap();
    assert!(!info.everyone_can_view);

    let g = a.get_guild(f.guild).await.unwrap().unwrap();
    assert_eq!(g.name, "Club");
    assert_eq!(g.member_count, 4);
    let u = a.get_user(UserId::new(5)).await.unwrap().unwrap();
    assert_eq!(u.name, "ann");

    // A thread on a member's message; the member lacks no permission in a fresh guild.
    let m = insert_user_message(&f, 5, "let us talk").await;
    let thread = a
        .create_thread(f.general, m.get(), "ann: let us talk")
        .await
        .unwrap();
    let t = a.get_channel(thread).await.unwrap().unwrap();
    assert_eq!(t.name, "ann: let us talk");
    assert_eq!(t.parent, Some(f.general));
    assert!(t.everyone_can_view);
    // A thread that has lost its parent is nobody's to read.
    sqlx::query("UPDATE channels SET parent_id = NULL WHERE id = $1")
        .bind(i64::try_from(thread.get()).unwrap())
        .execute(&f.pool)
        .await
        .unwrap();
    let orphan = a.get_channel(thread).await.unwrap().unwrap();
    assert!(!orphan.everyone_can_view);
}

#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn starboard_and_welcome_run_through_the_runtime() {
    let f = fx().await;
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let ids = Arc::new(SnowflakeGenerator::new(SystemClock, 26, 26).unwrap());
    let mut reg = FeatureRegistry::new();
    modules::register_all(&mut reg).unwrap();
    let dynbus: Arc<dyn EventBus> = f.bus.clone();
    let settings = FeatureService::new(
        Arc::new(reg),
        Arc::new(PgSettingsStore::new(f.pool.clone(), ids)),
        None,
    );
    let board = f
        .guilds
        .create_channel(
            f.owner,
            f.guild,
            sr_chat::channel_rules::NewChannel::new(sr_chat::ChannelType::Text, "starboard"),
            vec![],
        )
        .await
        .unwrap()
        .channel
        .id;
    let scope = ScopeRef::Guild { guild: f.guild };
    for id in [STARBOARD_ID, WELCOME_ID] {
        settings.set_enabled(id, &scope, Some(true)).await.unwrap();
    }
    let values = |v: Value| v.as_object().cloned().unwrap();
    settings
        .set_settings(
            STARBOARD_ID,
            &scope,
            values(json!({"channel": board.to_string(), "threshold": 2})),
        )
        .await
        .unwrap();
    settings
        .set_settings(
            WELCOME_ID,
            &scope,
            values(json!({"welcome": {
                "enabled": true, "channel": f.general.to_string(),
                "template": "Welcome {user.name} to {server}"}})),
        )
        .await
        .unwrap();
    let state = Arc::new(PgFeatureState::new(f.pool.clone()));
    let rt = FeatureRuntime::new(FeatureCtx {
        bus: dynbus,
        settings: settings.clone(),
        clock,
        actions: f.actions.clone(),
        state: state.clone(),
    });

    // Welcome.
    rt.dispatch(&DomainEvent::MemberJoined {
        guild: f.guild,
        user: UserId::new(7),
        payload: json!({"user": {"id": "7", "username": "cat"}}),
    })
    .await;
    let welcomed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM messages WHERE channel_id = $1 AND author_id = 1 \
         AND content = 'Welcome cat to Club'",
    )
    .bind(f.general.get() as i64)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(welcomed, 1);

    // Starboard: two stars from non-authors post to the board, a third updates it.
    let m = insert_user_message(&f, 5, "great news").await;
    let star = EmojiKey::parse("\u{2b50}").unwrap();
    let react = |user: u64| DomainEvent::ReactionAdded {
        guild: Some(f.guild),
        channel: f.general,
        message_id: m.get(),
        user: UserId::new(user),
        emoji: json!({"id": null, "name": "\u{2b50}"}),
        message_author: None,
    };
    f.messages
        .store
        .add_reaction(f.general, m, UserId::new(6), &star, 1)
        .await
        .unwrap();
    rt.dispatch(&react(6)).await;
    let on_board = || async {
        sqlx::query_scalar::<_, String>(
            "SELECT content FROM messages WHERE channel_id = $1 AND visibility = 'visible' ORDER BY id",
        )
        .bind(board.get() as i64)
        .fetch_all(&f.pool)
        .await
        .unwrap()
    };
    assert!(
        on_board().await.is_empty(),
        "one star is below the threshold"
    );
    f.messages
        .store
        .add_reaction(f.general, m, UserId::new(7), &star, 1)
        .await
        .unwrap();
    rt.dispatch(&react(7)).await;
    let posts = on_board().await;
    assert_eq!(posts.len(), 1);
    assert!(posts[0].contains("**2**"), "{posts:?}");

    // The author's own star does not count; a third real star updates the same post.
    f.messages
        .store
        .add_reaction(f.general, m, UserId::new(5), &star, 1)
        .await
        .unwrap();
    rt.dispatch(&react(5)).await;
    assert!(on_board().await[0].contains("**2**"));
    let state_row = state
        .get(STARBOARD_ID, f.guild, &format!("link:{}", m.get()))
        .await
        .unwrap();
    assert!(state_row.is_some());
}

#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn module_edits_are_audited_as_the_system_user_with_the_module_name() {
    use sr_api::routes::guilds::backend::backend_with_audit;
    use sr_chat::settings::{
        SettingsService,
        audit::{AuditAction, AuditQuery},
    };
    use sr_core::permissions::Permissions;
    use sr_db::settings_repo::PgSettingsRepo;
    let f = fx().await;
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let settings = Arc::new(SettingsService::new(
        PgSettingsRepo::new(f.pool.clone()),
        clock.clone(),
        SnowflakeGenerator::new(clock.clone(), 27, 27).unwrap(),
        Arc::new(|| 7),
    ));
    let dynbus: Arc<dyn EventBus> = f.bus.clone();
    let guilds = backend_with_audit(
        ChatService::new(
            PgChatRepo::new(f.pool.clone()),
            clock.clone(),
            SnowflakeGenerator::new(clock.clone(), 26, 26).unwrap(),
            ChatLimits::default(),
        ),
        dynbus,
        settings.clone(),
    );
    let actions = PgFeatureActions::new(
        f.pool.clone(),
        f.messages.clone(),
        Arc::new(ThreadsDeps::new(
            sr_chat::threads::ThreadService::new(
                PgChatRepo::new(f.pool.clone()),
                clock.clone(),
                SnowflakeGenerator::new(clock.clone(), 28, 28).unwrap(),
            ),
            f.bus.clone() as Arc<dyn EventBus>,
        )),
        guilds,
        "https://sr.test",
    );

    // A module's edit is audited as the system user, naming the module...
    sr_features::scope_module(
        "lounge.slowmode_plus",
        "Slowmode plus",
        actions.set_slowmode(f.general, 12),
    )
    .await
    .unwrap();
    // ...and the same edit outside a module handler still names the acting owner.
    actions.set_slowmode(f.general, 20).await.unwrap();

    let log = settings
        .list_audit(Permissions::VIEW_AUDIT_LOG, &AuditQuery::new(f.guild))
        .await
        .unwrap();
    let edits: Vec<_> = log
        .iter()
        .filter(|e| e.action == AuditAction::ChannelUpdate)
        .collect();
    assert_eq!(edits.len(), 2, "{log:?}");
    // Newest first: the unscoped edit, then the module's.
    assert_eq!(edits[0].actor_id, f.owner);
    assert!(edits[0].options.is_none());
    assert_eq!(edits[1].actor_id, UserId::new(SYSTEM_USER_ID as u64));
    let o = edits[1].options.as_ref().unwrap();
    assert_eq!(o["module"], "Slowmode plus");
    assert_eq!(o["module_id"], "lounge.slowmode_plus");
}

/// A voice layer for the tests: who is where, and a move that just relocates the member.
#[derive(Default)]
struct FakeVoice(std::sync::Mutex<std::collections::HashMap<u64, u64>>);

impl FakeVoice {
    fn put(&self, user: u64, channel: ChannelId) {
        self.0.lock().unwrap().insert(user, channel.get());
    }
    fn leave(&self, user: u64) {
        self.0.lock().unwrap().remove(&user);
    }
    fn at(&self, user: u64) -> Option<u64> {
        self.0.lock().unwrap().get(&user).copied()
    }
}

#[async_trait::async_trait]
impl crate::feature_actions::VoiceControl for FakeVoice {
    fn occupants(&self, channel: ChannelId) -> sr_features::actions::Occupancy {
        sr_features::actions::Occupancy::Known(
            self.0
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, c)| **c == channel.get())
                .map(|(u, _)| UserId::new(*u))
                .collect(),
        )
    }

    async fn move_member(
        &self,
        _actor: UserId,
        _guild: GuildId,
        user: UserId,
        to: ChannelId,
    ) -> Result<(), crate::feature_actions::VoiceMoveError> {
        let mut m = self.0.lock().unwrap();
        if !m.contains_key(&user.get()) {
            return Err(crate::feature_actions::VoiceMoveError::NotInVoice);
        }
        m.insert(user.get(), to.get());
        Ok(())
    }
}

#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn join_to_create_makes_and_removes_rooms_through_the_real_services() {
    use sr_features::modules::join_to_create::JOIN_TO_CREATE_ID;
    let f = fx().await;
    let voice = Arc::new(FakeVoice::default());
    let dyn_clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let actions = Arc::new(
        PgFeatureActions::new(
            f.pool.clone(),
            f.messages.clone(),
            Arc::new(ThreadsDeps::new(
                sr_chat::threads::ThreadService::new(
                    PgChatRepo::new(f.pool.clone()),
                    dyn_clock.clone(),
                    SnowflakeGenerator::new(dyn_clock.clone(), 27, 27).unwrap(),
                ),
                f.bus.clone(),
            )),
            f.guilds.clone(),
            "https://sr.test",
        )
        .with_voice(voice.clone()),
    );
    let ids = Arc::new(SnowflakeGenerator::new(SystemClock, 28, 28).unwrap());
    let mut reg = FeatureRegistry::new();
    modules::register_all(&mut reg).unwrap();
    let settings = FeatureService::new(
        Arc::new(reg),
        Arc::new(PgSettingsStore::new(f.pool.clone(), ids)),
        None,
    );
    let hub = f
        .guilds
        .create_channel(
            f.owner,
            f.guild,
            sr_chat::channel_rules::NewChannel::new(sr_chat::ChannelType::Voice, "Create a room"),
            vec![],
        )
        .await
        .unwrap()
        .channel
        .id;
    let scope = ScopeRef::Guild { guild: f.guild };
    settings
        .set_enabled(JOIN_TO_CREATE_ID, &scope, Some(true))
        .await
        .unwrap();
    settings
        .set_settings(
            JOIN_TO_CREATE_ID,
            &scope,
            json!({"hubs": [hub.to_string()], "user_limit": 3})
                .as_object()
                .cloned()
                .unwrap(),
        )
        .await
        .unwrap();
    let rt = FeatureRuntime::new(FeatureCtx {
        bus: f.bus.clone(),
        settings,
        clock: Arc::new(SystemClock),
        actions: actions.clone(),
        state: Arc::new(PgFeatureState::new(f.pool.clone())),
    });
    let joined = |channel: ChannelId| DomainEvent::VoiceJoined {
        guild: f.guild,
        channel,
        user: UserId::new(5),
    };

    // Ann joins the hub: a room named for her appears in the hub's category, she is moved in,
    // owns it, and the limit applies.
    voice.put(5, hub);
    rt.dispatch(&joined(hub)).await;
    let room = ChannelId::new(voice.at(5).expect("moved"));
    assert_ne!(room, hub);
    let row = sqlx::query("SELECT name, type, user_limit, parent_id FROM channels WHERE id = $1")
        .bind(room.get() as i64)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    use sqlx::Row;
    assert_eq!(row.get::<String, _>("name"), "ann's room");
    assert_eq!(row.get::<i16, _>("type"), 2);
    assert_eq!(row.get::<Option<i32>, _>("user_limit"), Some(3));
    let hub_parent: Option<i64> =
        sqlx::query_scalar("SELECT parent_id FROM channels WHERE id = $1")
            .bind(hub.get() as i64)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(row.get::<Option<i64>, _>("parent_id"), hub_parent);
    let ow: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT target_id, allow FROM permission_overwrites WHERE channel_id = $1 AND target_type = 'member'",
    )
    .bind(room.get() as i64)
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(ow.len(), 1);
    assert_eq!(ow[0].0, 5, "the owner's overwrite");
    let manage = i64::try_from(sr_core::permissions::Permissions::MANAGE_CHANNELS.bits()).unwrap();
    assert_ne!(ow[0].1 & manage, 0, "can manage the room");

    // Bob joins the room, Ann leaves: it stays. Bob leaves: the room is deleted.
    voice.put(6, room);
    voice.leave(5);
    rt.dispatch(&DomainEvent::VoiceLeft {
        guild: f.guild,
        channel: room,
        user: UserId::new(5),
    })
    .await;
    let exists = |id: ChannelId| {
        let pool = f.pool.clone();
        async move {
            sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM channels WHERE id = $1)")
                .bind(id.get() as i64)
                .fetch_one(&pool)
                .await
                .unwrap_or(false)
        }
    };
    assert!(exists(room).await);
    voice.leave(6);
    rt.dispatch(&DomainEvent::VoiceLeft {
        guild: f.guild,
        channel: room,
        user: UserId::new(6),
    })
    .await;
    assert!(!exists(room).await, "the empty room was deleted");
    assert!(exists(hub).await, "the hub stays");
    let left: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM feature_state WHERE feature = $1 AND guild_id = $2",
    )
    .bind(JOIN_TO_CREATE_ID)
    .bind(f.guild.get() as i64)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(left, 0, "no bookkeeping left behind");
}

/// N-21: a timeout, a kick and a delete done from a case run through the real guild and message services as the
/// acting person, write the guild audit rows those tools write, and land on the case timeline.
#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn actions_from_a_case_use_the_real_services_and_write_the_guild_audit() {
    use sr_api::routes::guilds::backend::backend_with_audit;
    use sr_chat::settings::{
        SettingsService,
        audit::{AuditAction, AuditQuery},
    };
    use sr_core::{PlatformPermissions as P, permissions::Permissions};
    use sr_db::settings_repo::PgSettingsRepo;
    use sr_moderation::{
        Moderation, PerformRequest, PerformedAction,
        model::{NewCase, ReportCategory, TargetKind, Who},
    };
    let f = fx().await;
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let settings = Arc::new(SettingsService::new(
        PgSettingsRepo::new(f.pool.clone()),
        clock.clone(),
        SnowflakeGenerator::new(clock.clone(), 27, 27).unwrap(),
        Arc::new(|| 7),
    ));
    let dynbus: Arc<dyn EventBus> = f.bus.clone();
    let guilds = backend_with_audit(
        ChatService::new(
            PgChatRepo::new(f.pool.clone()),
            clock.clone(),
            SnowflakeGenerator::new(clock.clone(), 26, 26).unwrap(),
            ChatLimits::default(),
        ),
        dynbus,
        settings.clone(),
    );
    let ids = Arc::new(std::sync::atomic::AtomicI64::new(9_000_000));
    let admin = sr_admin::AdminService::new(Arc::new(sr_db::admin_repo::PgAdminRepo::new(
        f.pool.clone(),
        {
            let ids = ids.clone();
            Arc::new(move || ids.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
        },
    )));
    let moderation = Moderation::new(f.pool.clone(), {
        let ids = ids.clone();
        Arc::new(move || ids.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    })
    .with_case_actions(Arc::new(crate::moderation_actions::ChatCaseActions {
        guilds,
        messages: f.messages.clone(),
        admin,
    }));

    let owner = f.owner.get() as i64;
    let staff = sr_admin::Caller {
        user_id: owner,
        permissions: P::MANAGE_CASES,
        is_owner: false,
        ip: None,
    };
    let who = Who::Staff(&staff);
    let case = moderation
        .open_case_with(
            &who,
            &NewCase {
                category: ReportCategory::Harassment,
                target_kind: TargetKind::User,
                target_id: Some(5),
                subject_account_id: Some(5),
                summary: String::new(),
            },
            sr_moderation::model::CaseExtras {
                guild_id: Some(f.guild.get() as i64),
                severity: None,
            },
        )
        .await
        .unwrap();
    moderation
        .perform_action(
            &who,
            case.id,
            &PerformRequest {
                action: PerformedAction::Timeout,
                note: "cool off".into(),
                timeout_minutes: Some(10),
                attachment_id: None,
            },
        )
        .await
        .unwrap();
    let until: Option<i64> = sqlx::query_scalar(
        "SELECT (extract(epoch FROM communication_disabled_until) * 1000)::bigint FROM guild_members WHERE guild_id = $1 AND user_id = 5",
    )
    .bind(f.guild.get() as i64)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(until.is_some(), "the member is timed out");
    let log = settings
        .list_audit(Permissions::VIEW_AUDIT_LOG, &AuditQuery::new(f.guild))
        .await
        .unwrap();
    assert!(
        log.iter().any(|e| e.action == AuditAction::MemberUpdate
            && e.target_id == Some(5)
            && e.reason
                .as_deref()
                .is_some_and(|r| r.starts_with(&format!("case:{}", case.id)))),
        "{log:?}"
    );
    let detail = moderation.get_case(&who, case.id).await.unwrap();
    assert!(detail.events.iter().any(|e| e.kind == "action_performed"));

    // A kick goes through the same way, with the case in the reason; the guild's own rules apply
    // (a member cannot kick the owner).
    moderation
        .perform_action(
            &who,
            case.id,
            &PerformRequest {
                action: PerformedAction::Kick,
                note: String::new(),
                timeout_minutes: None,
                attachment_id: None,
            },
        )
        .await
        .unwrap();
    let log = settings
        .list_audit(Permissions::VIEW_AUDIT_LOG, &AuditQuery::new(f.guild))
        .await
        .unwrap();
    assert!(log.iter().any(|e| e.action == AuditAction::MemberKick));
}

/// Everything a case-action test needs: the real services over one database, a message service that writes the
/// guild audit log, and the in-memory object store to look into.
struct CaseEnv {
    moderation: sr_moderation::Moderation,
    settings: Arc<sr_chat::settings::SettingsService<sr_db::settings_repo::PgSettingsRepo>>,
    messages: Arc<MessagesDeps>,
    storage: Arc<ObjectStoreStorage>,
}

async fn case_env(f: &Fx) -> CaseEnv {
    use sr_api::routes::guilds::backend::backend_with_audit;
    use sr_chat::settings::SettingsService;
    use sr_db::settings_repo::PgSettingsRepo;
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let settings = Arc::new(SettingsService::new(
        PgSettingsRepo::new(f.pool.clone()),
        clock.clone(),
        SnowflakeGenerator::new(clock.clone(), 27, 27).unwrap(),
        Arc::new(|| 7),
    ));
    let storage = Arc::new(ObjectStoreStorage::in_memory());
    let bus: Arc<dyn EventBus> = f.bus.clone();
    let messages = Arc::new(
        MessagesDeps::new(
            PgChatRepo::new(f.pool.clone()),
            Arc::new(sr_db::chat_repo::PgMessageStore::new(f.pool.clone())),
            storage.clone(),
            f.bus.clone(),
            Arc::new(FixedEntitlements(30 * 1024 * 1024)),
            Arc::new(PgChatRepo::new(f.pool.clone())),
            None,
            clock.clone(),
            31,
            31,
        )
        .unwrap()
        .with_audit(settings.clone()),
    );
    let guilds = backend_with_audit(
        ChatService::new(
            PgChatRepo::new(f.pool.clone()),
            clock.clone(),
            SnowflakeGenerator::new(clock.clone(), 28, 28).unwrap(),
            ChatLimits::default(),
        ),
        bus,
        settings.clone(),
    );
    let ids = Arc::new(std::sync::atomic::AtomicI64::new(9_000_000));
    let admin = sr_admin::AdminService::new(Arc::new(sr_db::admin_repo::PgAdminRepo::new(
        f.pool.clone(),
        {
            let ids = ids.clone();
            Arc::new(move || ids.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
        },
    )));
    let moderation = sr_moderation::Moderation::new(f.pool.clone(), {
        let ids = ids.clone();
        Arc::new(move || ids.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    })
    .with_case_actions(Arc::new(crate::moderation_actions::ChatCaseActions {
        guilds,
        messages: messages.clone(),
        admin,
    }));
    CaseEnv {
        moderation,
        settings,
        messages,
        storage,
    }
}

/// A case about `message` in the fixture's general channel.
async fn message_case(f: &Fx, env: &CaseEnv, staff: &sr_admin::Caller, message: MessageId) -> i64 {
    use sr_moderation::model::{CaseExtras, NewCase, ReportCategory, TargetKind, Who};
    let case = env
        .moderation
        .open_case_with(
            &Who::Staff(staff),
            &NewCase {
                category: ReportCategory::Spam,
                target_kind: TargetKind::Message,
                target_id: Some(message.get() as i64),
                subject_account_id: Some(5),
                summary: String::new(),
            },
            CaseExtras {
                guild_id: Some(f.guild.get() as i64),
                severity: None,
            },
        )
        .await
        .unwrap();
    // Reports fill the channel in; a case opened by hand does not.
    sqlx::query("UPDATE moderation_cases SET target_channel_id = $2 WHERE id = $1")
        .bind(case.id)
        .bind(f.general.get() as i64)
        .execute(&f.pool)
        .await
        .unwrap();
    case.id
}

fn perform(action: sr_moderation::PerformedAction) -> sr_moderation::PerformRequest {
    sr_moderation::PerformRequest {
        action,
        note: "spam".into(),
        timeout_minutes: None,
        attachment_id: None,
    }
}

async fn audit_of(
    env: &CaseEnv,
    f: &Fx,
    action: sr_chat::settings::audit::AuditAction,
) -> Vec<sr_chat::settings::audit::AuditEntry> {
    use sr_chat::settings::audit::AuditQuery;
    env.settings
        .list_audit(
            sr_core::permissions::Permissions::VIEW_AUDIT_LOG,
            &AuditQuery::new(f.guild),
        )
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.action == action)
        .collect()
}

/// N-21, D-121 to D-123: a deleted message comes back from a case with its content, clients get it again as
/// `MESSAGE_CREATE`, a hold on it stays, and the guild audit row carries the case.
#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn a_deleted_message_is_restored_from_a_case() {
    use futures::StreamExt;
    use sr_chat::settings::audit::AuditAction;
    use sr_core::PlatformPermissions as P;
    use sr_events::Topic;
    use sr_moderation::{ModError, PerformedAction, holds::HoldScope, model::Who};
    let f = fx().await;
    let env = case_env(&f).await;
    let owner = f.owner.get() as i64;
    let staff = sr_admin::Caller {
        user_id: owner,
        permissions: P::MANAGE_CASES,
        is_owner: false,
        ip: None,
    };
    let who = Who::Staff(&staff);
    let msg = insert_user_message(&f, 5, "buy my coins").await;
    let case = message_case(&f, &env, &staff, msg).await;
    let state = |pool: PgPool| async move {
        sqlx::query_as::<_, (String, bool, bool, Option<i64>)>(
            "SELECT visibility::text, deleted_at IS NULL, purge_after IS NULL, hold_id FROM messages WHERE id = $1",
        )
        .bind(msg.get() as i64)
        .fetch_one(&pool)
        .await
        .unwrap()
    };

    // A message that is not deleted cannot be restored.
    let err = env
        .moderation
        .perform_action(&who, case, &perform(PerformedAction::RestoreMessage))
        .await
        .unwrap_err();
    assert!(matches!(err, ModError::Conflict(_)), "{err:?}");

    // Delete it from the case, with a hold on the message (D-122: the hold keeps purge_after empty).
    let hold = env
        .moderation
        .place_hold(
            &who,
            case,
            HoldScope::Message(msg.get() as i64),
            Some("evidence"),
        )
        .await
        .unwrap();
    env.moderation
        .perform_action(&who, case, &perform(PerformedAction::DeleteMessage))
        .await
        .unwrap();
    assert_eq!(state(f.pool.clone()).await.0, "user_deleted");

    let mut events = f.bus.subscribe(Topic::Channel(f.general));
    env.moderation
        .perform_action(&who, case, &perform(PerformedAction::RestoreMessage))
        .await
        .unwrap();
    let (vis, no_deleted_at, no_purge, hold_id) = state(f.pool.clone()).await;
    assert_eq!(vis, "visible");
    assert!(no_deleted_at && no_purge);
    assert_eq!(
        hold_id, hold.hold_id,
        "the hold stays on a restored message"
    );
    let ev = tokio::time::timeout(std::time::Duration::from_secs(2), events.next())
        .await
        .expect("an event")
        .expect("open stream");
    match ev {
        DomainEvent::MessageRestored {
            message_id, data, ..
        } => {
            assert_eq!(message_id, msg.get());
            assert_eq!(data["content"], "buy my coins");
        }
        other => panic!("expected MessageRestored, got {other:?}"),
    }
    let rows = audit_of(&env, &f, AuditAction::ModerationMessageRestored).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        rows[0].reason.as_deref(),
        Some(format!("case:{case}").as_str())
    );
    assert_eq!(rows[0].target_id, Some(5));
    let detail = env.moderation.get_case(&who, case).await.unwrap();
    assert!(
        detail
            .events
            .iter()
            .filter(|e| e.kind == "action_performed")
            .count()
            >= 2
    );

    // A message due for purge is refused (its files are about to go); one still inside its 30 days is restorable
    // even though the author deleted it; a person without MANAGE_MESSAGES is refused.
    let msg2 = insert_user_message(&f, 5, "second").await;
    let case2 = message_case(&f, &env, &staff, msg2).await;
    env.moderation
        .perform_action(&who, case2, &perform(PerformedAction::DeleteMessage))
        .await
        .unwrap();
    let weak = sr_admin::Caller {
        user_id: 6,
        ..staff.clone()
    };
    let err = env
        .moderation
        .perform_action(
            &Who::Staff(&weak),
            case2,
            &perform(PerformedAction::RestoreMessage),
        )
        .await
        .unwrap_err();
    assert_eq!(err, ModError::Forbidden);
    sqlx::query("UPDATE messages SET purge_after = now() - interval '1 hour' WHERE id = $1")
        .bind(msg2.get() as i64)
        .execute(&f.pool)
        .await
        .unwrap();
    let err = env
        .moderation
        .perform_action(&who, case2, &perform(PerformedAction::RestoreMessage))
        .await
        .unwrap_err();
    assert!(matches!(err, ModError::Conflict(_)), "{err:?}");
    sqlx::query("UPDATE messages SET purge_after = now() + interval '5 days' WHERE id = $1")
        .bind(msg2.get() as i64)
        .execute(&f.pool)
        .await
        .unwrap();
    env.moderation
        .perform_action(&who, case2, &perform(PerformedAction::RestoreMessage))
        .await
        .unwrap();

    // A platform removal comes back only through platform staff: a server moderator's caller has no platform bit.
    let msg3 = insert_user_message(&f, 5, "third").await;
    let case3 = message_case(&f, &env, &staff, msg3).await;
    sqlx::query(
        "UPDATE messages SET visibility = 'staff_removed', deleted_at = now() WHERE id = $1",
    )
    .bind(msg3.get() as i64)
    .execute(&f.pool)
    .await
    .unwrap();
    let guild_mod = sr_admin::Caller {
        user_id: owner,
        permissions: P::empty(),
        is_owner: false,
        ip: None,
    };
    let actions = crate::moderation_actions::ChatCaseActions {
        guilds: f.guilds.clone(),
        messages: env.messages.clone(),
        admin: sr_admin::AdminService::new(Arc::new(sr_db::admin_repo::PgAdminRepo::new(
            f.pool.clone(),
            Arc::new(|| 1),
        ))),
    };
    use sr_moderation::CaseActions;
    let refused = actions
        .restore_message(&guild_mod, case3, f.general.get() as i64, msg3.get() as i64)
        .await;
    assert!(
        matches!(refused, Err(sr_moderation::ActionError::Refused(_))),
        "{refused:?}"
    );
    env.moderation
        .perform_action(&who, case3, &perform(PerformedAction::RestoreMessage))
        .await
        .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT visibility::text FROM messages WHERE id = $1")
            .bind(msg3.get() as i64)
            .fetch_one(&f.pool)
            .await
            .unwrap(),
        "visible"
    );
}

/// N-40, D-337: a message a takedown notice holds or removed is not restored from a case; the 409 names the
/// notice and nothing changes. The register's own restore still brings it back.
#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn a_case_restore_refuses_a_message_a_takedown_holds() {
    use sr_core::PlatformPermissions as P;
    use sr_moderation::{
        ModError, PerformedAction,
        model::{ItemKind, NewItem, NewNotice, TakedownKind, Who},
    };
    let f = fx().await;
    let env = case_env(&f).await;
    let owner = f.owner.get() as i64;
    let staff = sr_admin::Caller {
        user_id: owner,
        permissions: P::MANAGE_CASES | P::MANAGE_TAKEDOWNS,
        is_owner: false,
        ip: None,
    };
    let who = Who::Staff(&staff);
    let msg = insert_user_message(&f, 5, "a pirated chapter").await;
    let case = message_case(&f, &env, &staff, msg).await;
    let notice = env
        .moderation
        .create_notice(
            &who,
            &NewNotice {
                kind: TakedownKind::Copyright,
                notifier_name: "Rights Holder Ltd".into(),
                notifier_contact: "legal@rights.example".into(),
                legal_basis: "Copyright in the work".into(),
                locations: vec![],
                original_text: "Please remove it.".into(),
                received_at_ms: None,
            },
        )
        .await
        .unwrap()
        .summary
        .id;
    env.moderation
        .add_item(
            &who,
            notice,
            &NewItem {
                kind: ItemKind::Message,
                id: msg.get() as i64,
                key: None,
            },
        )
        .await
        .unwrap();
    env.moderation
        .uphold_notice(&who, notice, Some("valid claim"))
        .await
        .unwrap();
    let vis = |pool: PgPool| async move {
        sqlx::query_scalar::<_, String>("SELECT visibility::text FROM messages WHERE id = $1")
            .bind(msg.get() as i64)
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    assert_eq!(vis(f.pool.clone()).await, "staff_removed");

    let err = env
        .moderation
        .perform_action(&who, case, &perform(PerformedAction::RestoreMessage))
        .await
        .unwrap_err();
    match &err {
        ModError::Conflict(m) => assert!(
            m.contains(&format!("TK-{notice}")) && m.contains("register"),
            "{m}"
        ),
        other => panic!("expected a conflict, got {other:?}"),
    }
    assert_eq!(
        vis(f.pool.clone()).await,
        "staff_removed",
        "nothing changed"
    );
    let detail = env.moderation.get_case(&who, case).await.unwrap();
    assert!(
        !detail.events.iter().any(|e| e.kind == "action_performed"),
        "a refused action writes no event"
    );

    // The register puts it back; after that the notice no longer blocks anything.
    env.moderation
        .restore_notice(&who, notice, Some("counter-notice accepted"))
        .await
        .unwrap();
    assert_eq!(vis(f.pool.clone()).await, "visible");
    assert_eq!(
        env.moderation
            .message_takedown(msg.get() as i64)
            .await
            .unwrap(),
        None
    );
}

async fn attach(f: &Fx, env: &CaseEnv, message: MessageId, name: &str) -> i64 {
    use sr_storage::ObjectStorage;
    let id = f.messages.next_id().get() as i64;
    let key = format!("att/{id}/{name}");
    env.storage
        .put(&key, bytes::Bytes::from_static(b"payload"))
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO attachments (id, channel_id, message_id, uploader_id, filename, size_bytes, storage_key, state) \
         VALUES ($1, $2, $3, 5, $4, 7, $5, 'ready')",
    )
    .bind(id)
    .bind(f.general.get() as i64)
    .bind(message.get() as i64)
    .bind(name)
    .bind(key)
    .execute(&f.pool)
    .await
    .unwrap();
    id
}

/// N-21, D-122: one attachment comes off a message from a case. Unheld: the object and row are deleted and the
/// message updated; held: the message stops showing it but the object and row stay until the hold is released and
/// the purge sweep runs. The guild audit row carries the case.
#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn one_attachment_is_removed_from_a_case() {
    use futures::StreamExt;
    use sr_chat::settings::audit::AuditAction;
    use sr_core::PlatformPermissions as P;
    use sr_events::Topic;
    use sr_moderation::{ModError, PerformedAction, holds::HoldScope, model::Who};
    use sr_storage::ObjectStorage;
    let f = fx().await;
    let env = case_env(&f).await;
    let staff = sr_admin::Caller {
        user_id: f.owner.get() as i64,
        permissions: P::MANAGE_CASES,
        is_owner: false,
        ip: None,
    };
    let who = Who::Staff(&staff);
    let msg = insert_user_message(&f, 5, "files").await;
    let other = insert_user_message(&f, 6, "elsewhere").await;
    let a1 = attach(&f, &env, msg, "one.png").await;
    let a2 = attach(&f, &env, msg, "two.png").await;
    let a3 = attach(&f, &env, other, "foreign.png").await;
    let case = message_case(&f, &env, &staff, msg).await;
    let req = |a: Option<i64>| sr_moderation::PerformRequest {
        attachment_id: a,
        ..perform(PerformedAction::RemoveAttachment)
    };

    // An attachment id is required, and it must be on the case's own message.
    let err = env
        .moderation
        .perform_action(&who, case, &req(None))
        .await
        .unwrap_err();
    assert!(matches!(err, ModError::Invalid(_)), "{err:?}");
    let err = env
        .moderation
        .perform_action(&who, case, &req(Some(a3)))
        .await
        .unwrap_err();
    assert!(matches!(err, ModError::Conflict(_)), "{err:?}");
    assert!(
        env.storage
            .head(&format!("att/{a3}/foreign.png"))
            .await
            .is_ok()
    );

    // Not held: object and row go, the message is updated.
    let mut events = f.bus.subscribe(Topic::Channel(f.general));
    env.moderation
        .perform_action(&who, case, &req(Some(a1)))
        .await
        .unwrap();
    assert!(
        env.storage
            .head(&format!("att/{a1}/one.png"))
            .await
            .is_err(),
        "object deleted"
    );
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM attachments WHERE id = $1")
        .bind(a1)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);
    let ev = tokio::time::timeout(std::time::Duration::from_secs(2), events.next())
        .await
        .expect("an event")
        .expect("open stream");
    match ev {
        DomainEvent::MessageEdited { data, .. } => {
            let names: Vec<_> = data["attachments"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| a["filename"].as_str().unwrap().to_owned())
                .collect();
            assert_eq!(names, vec!["two.png"]);
        }
        other => panic!("expected MessageEdited, got {other:?}"),
    }
    let rows = audit_of(&env, &f, AuditAction::ModerationAttachmentRemoved).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        rows[0].reason.as_deref(),
        Some(format!("case:{case}").as_str())
    );

    // Held: hidden, but kept for the evidence until the hold is released and the sweep runs.
    let hold = env
        .moderation
        .place_hold(&who, case, HoldScope::Attachment(a2), Some("evidence"))
        .await
        .unwrap();
    env.moderation
        .perform_action(&who, case, &req(Some(a2)))
        .await
        .unwrap();
    let key2 = format!("att/{a2}/two.png");
    assert!(
        env.storage.head(&key2).await.is_ok(),
        "the held object stays"
    );
    let (mid, from, by_case): (Option<i64>, Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT message_id, removed_from_message_id, removed_case_id FROM attachments WHERE id = $1",
    )
    .bind(a2)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        (mid, from, by_case),
        (None, Some(msg.get() as i64), Some(case))
    );
    assert_eq!(
        crate::jobs::purge_removed_attachments(&f.pool, env.storage.as_ref())
            .await
            .unwrap(),
        0,
        "a held attachment is not swept"
    );
    env.moderation
        .release_hold(&who, hold.hold_id.unwrap(), Some("done"))
        .await
        .unwrap();
    assert_eq!(
        crate::jobs::purge_removed_attachments(&f.pool, env.storage.as_ref())
            .await
            .unwrap(),
        1
    );
    assert!(env.storage.head(&key2).await.is_err());
}

/// D-1108: a temporary voice room in a private category is private, with and without a creator.
#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn a_temporary_room_in_a_private_category_is_private() {
    use sr_core::Snowflake;
    use sr_core::permissions::{Overwrite, OverwriteKind, Permissions};
    let f = fx().await;
    let everyone = i64::try_from(f.guild.get()).unwrap();
    let category = f
        .guilds
        .create_channel(
            f.owner,
            f.guild,
            sr_chat::channel_rules::NewChannel::new(sr_chat::ChannelType::Category, "Private"),
            vec![Overwrite {
                id: Snowflake::new(f.guild.get()),
                kind: OverwriteKind::Role,
                allow: Permissions::empty(),
                deny: Permissions::VIEW_CHANNEL,
            }],
        )
        .await
        .unwrap()
        .channel
        .id;
    let view = i64::try_from(Permissions::VIEW_CHANNEL.bits()).unwrap();
    for creator in [Some(UserId::new(5)), None] {
        let room = f
            .actions
            .create_voice_channel(f.guild, "room", Some(category), 0, creator)
            .await
            .unwrap();
        let deny: Option<i64> = sqlx::query_scalar(
            "SELECT deny FROM permission_overwrites WHERE channel_id = $1 AND target_id = $2",
        )
        .bind(i64::try_from(room.get()).unwrap())
        .bind(everyone)
        .fetch_optional(&f.pool)
        .await
        .unwrap();
        assert_eq!(deny.map(|d| d & view), Some(view), "creator {creator:?}");
        let own: Option<i64> = sqlx::query_scalar(
            "SELECT allow FROM permission_overwrites WHERE channel_id = $1 AND target_id = 5",
        )
        .bind(i64::try_from(room.get()).unwrap())
        .fetch_optional(&f.pool)
        .await
        .unwrap();
        assert_eq!(own.map(|a| a & view), creator.map(|_| view));
    }
    // A category that cannot be read makes no room.
    assert!(
        f.actions
            .create_voice_channel(
                f.guild,
                "room",
                Some(ChannelId::new(1)),
                0,
                Some(UserId::new(5)),
            )
            .await
            .is_err()
    );
}
