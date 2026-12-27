//! D-1060: every table with an account column is either cleared when an account is deleted or kept for a
//! stated reason. Run with a scratch Postgres:
//! `SR_TEST_DATABASE_URL=postgres://... cargo test -p sr-db --test account_deletion_inventory -- --ignored`

use std::collections::BTreeSet;

use sr_db::{PgPool, account_deletion::delete_account, testing::TestDb};

/// Tables whose rows (all, or those that only served the member) go with the account.
const CLEARED: &[&str] = &[
    "account_known_devices",
    "activity_proxy_tokens",
    "app_testers",
    "arcade_coming_soon_notify",
    "bridge_message_map",
    "bug_reports",
    "channel_notification_overrides",
    "channel_recipients",
    "cinema_downloads",
    "cinema_lists",
    "cinema_progress",
    "cinema_user_state",
    "cinema_watching",
    "email_tokens",
    "guild_applications",
    "guild_members",
    "invite_card_claims",
    "jukebox_listeners",
    "loot_tables",
    "message_bookmarks",
    "mfa_totp",
    "music_favorites",
    "music_playlists",
    "music_recent",
    "notification_settings",
    "oauth2_grants",
    "passkey_credentials",
    "profile_guestbook",
    "profile_media",
    "profile_privacy",
    "push_subscriptions",
    "read_states",
    "reading_bookmarks",
    "reading_downloads",
    "reading_follows",
    "reading_lists",
    "reading_notification_state",
    "reading_presence",
    "reading_progress",
    "recovery_codes",
    "relationships",
    "reminders",
    "scheduled_messages",
    "scratch_notes",
    "status_ring_posts",
    "status_rings",
    "thread_members",
    "trusted_devices",
    "tv_favorites",
    "tv_reminders",
    "user_birthdays",
    "user_connections",
    "user_ignores",
    "user_notes",
    "user_patron_notices",
    "user_presence_prefs",
    "user_primary_guilds",
    "user_privacy",
    "user_settings",
];

/// Tables that keep their rows, with the reason.
const KEPT: &[(&str, &[&str])] = &[
    (
        "contributed for others, stays under \"Deleted User\" (D-029, D-572, D-617)",
        &[
            "cinema_comment_likes",
            "cinema_comments",
            "cinema_ratings",
            "cinema_review_votes",
            "cinema_reviews",
            "content_request_votes",
            "contribution_credits",
            "jukebox_votes",
            "messages",
            "packages",
            "poll_votes",
            "reactions",
            "reading_chapter_ratings",
            "reading_comment_likes",
            "reading_comments",
            "reading_ratings",
            "reading_review_votes",
            "reading_reviews",
            "reading_uploads",
            "scrapbook_entries",
            "suggestions",
        ],
    ),
    (
        "safety, staff, money or legal record (D-124, D-212)",
        &[
            "account_delete_requests",
            "appointment_delegations",
            "cinema_reports",
            "data_requests",
            "deleted_accounts",
            "developer_requests",
            "entitlement_grants",
            "external_identities",
            "guild_bans",
            "invite_credits_ledger",
            "login_events",
            "member_restrictions",
            "message_self_deletes",
            "moderation_case_notes",
            "moderation_reports",
            "moderation_subtree_nodes",
            "payment_invoices",
            "reading_comment_reports",
            "staff_appointment_offers",
            "staff_appointments",
            "watch_party_bans",
        ],
    ),
    (
        "belongs to a server, a bot or a shared object that outlives the member",
        &[
            "applications",
            "arcade_build_vouches",
            "birthday_announcements",
            "bot_tokens",
            "bridge_integration_authors",
            "channels_all",
            "guild_scheduled_event_users",
            "guilds",
            "ingest_sources",
            "interactions",
            "member_roles",
            "tv_channels",
        ],
    ),
    (
        "cleared by its own job or with its parent object",
        &[
            "activity_participants",
            "data_exports",
            "sessions",
            "storage_mount_part_notes",
            "storage_mount_uploads",
            "storage_mounts",
            "submission_upload_bytes",
            "watch_party_members",
        ],
    ),
    (
        "kept so a later join or listing still respects it: counters and opt-outs",
        &[
            "account_activity",
            "app_tester_declines",
            "donor_preferences",
            "member_xp",
            "member_xp_optout",
        ],
    ),
];

#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn every_table_with_an_account_column_is_cleared_or_kept_for_a_reason() {
    let db = TestDb::new().await.unwrap();
    let found: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT c.relname::text FROM pg_attribute a \
         JOIN pg_class c ON c.oid = a.attrelid \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = current_schema() AND c.relkind IN ('r', 'p') AND NOT c.relispartition \
         AND a.attnum > 0 AND NOT a.attisdropped \
         AND a.attname IN ('user_id', 'account_id', 'author_id', 'owner_id', 'owner_user_id', 'reporter_id')",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    let found: BTreeSet<&str> = found.iter().map(String::as_str).collect();
    let mut listed = BTreeSet::new();
    for table in CLEARED
        .iter()
        .chain(KEPT.iter().flat_map(|(_, tables)| tables.iter()))
    {
        assert!(listed.insert(*table), "{table} is listed twice");
    }
    let unlisted: Vec<_> = found.difference(&listed).collect();
    let stale: Vec<_> = listed.difference(&found).collect();
    assert!(
        unlisted.is_empty(),
        "decide what deletion does with {unlisted:?}"
    );
    assert!(stale.is_empty(), "no such table or column: {stale:?}");
    db.cleanup().await.unwrap();
}

async fn exec(pool: &PgPool, sql: &str) {
    sqlx::query(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .expect(sql);
}

async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_owned()))
        .fetch_one(pool)
        .await
        .expect(sql)
}

#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn deletion_removes_birthdays_reminders_unsent_text_and_private_lists() {
    let db = TestDb::new().await.unwrap();
    let pool = db.pool();
    exec(pool, "INSERT INTO persons (id) VALUES (1)").await;
    exec(
        pool,
        "INSERT INTO accounts (id, person_id, username, email, password_hash) \
         VALUES (1, 1, 'leaving', 'leaving@example.test', 'x')",
    )
    .await;
    exec(pool, "INSERT INTO channels (id, type) VALUES (70, 3)").await;
    exec(
        pool,
        "INSERT INTO user_birthdays (user_id, month, day) VALUES (1, 2, 3)",
    )
    .await;
    exec(
        pool,
        "INSERT INTO reminders (id, user_id, note, remind_at) VALUES (10, 1, 'private', now())",
    )
    .await;
    exec(
        pool,
        "INSERT INTO scheduled_messages (id, author_id, channel_id, content, send_at) \
         VALUES (11, 1, 70, 'unsent', now() + interval '1 day')",
    )
    .await;
    exec(
        pool,
        "INSERT INTO scheduled_messages (id, author_id, channel_id, content, send_at, status) \
         VALUES (15, 1, 70, 'never sent', now(), 'failed')",
    )
    .await;
    exec(
        pool,
        "INSERT INTO music_playlists (id, owner_user_id, name) VALUES (12, 1, 'mine')",
    )
    .await;
    exec(
        pool,
        "INSERT INTO reading_lists (id, owner_id, name, visibility) \
         VALUES (13, 1, 'private', 'private'), (14, 1, 'shared', 'public')",
    )
    .await;

    delete_account(pool, 1, 9001).await.unwrap().unwrap();

    for sql in [
        "SELECT count(*) FROM user_birthdays",
        "SELECT count(*) FROM reminders",
        "SELECT count(*) FROM scheduled_messages",
        "SELECT count(*) FROM music_playlists",
    ] {
        assert_eq!(count(pool, sql).await, 0, "{sql}");
    }
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM reading_lists WHERE visibility = 'public'"
        )
        .await,
        1
    );
    assert_eq!(count(pool, "SELECT count(*) FROM reading_lists").await, 1);
    db.cleanup().await.unwrap();
}
