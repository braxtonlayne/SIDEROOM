//! Account deletion: self-service (LNG-USET-007) and staff erasure (D-1104); D-029, D-124, doc 09, doc 06 section 2.
//!
//! The account row is never removed: messages keep their author and staff keep the full
//! record. What goes is everything that makes the account usable or identifiable:
//!
//! * the row is scrubbed to "Deleted User" (username `deleted.<id>`, placeholder email, no
//!   avatar, banner, bio, pronouns or colours, unusable password) and set to `deleted`;
//! * sessions (their addresses, browser strings and device names are blanked), sign-in attempt
//!   addresses, trusted devices, second factors, passkeys, e-mail tokens and bot tokens go;
//! * friendships, blocks, ignores, notes, server and group-DM memberships go;
//! * open platform invites are revoked and the unspent invite credits are forfeited (a
//!   negative row in the append-only ledger);
//! * the original username, e-mail and display name are archived in `deleted_accounts`, with whether
//!   the address was verified (registration matches verified archived addresses, D-1104),
//!   for staff, and the username stays reserved for 30 days;
//! * every other row that only served the member goes too (D-1060): birthday, reminders, scheduled
//!   messages, message bookmarks, push subscriptions, music favourites, recent list and personal
//!   playlists, series follows, TV favourites and reminders, thread memberships, reading lists that
//!   are not public;
//! * Discord links (`external_identities`) stay, so the same Discord identity cannot be
//!   used to register again (D-030);
//! * personal state that only served the member goes (D-617): Cinema progress, reading
//!   progress and bookmarks, scratch notes, personal loot tables, saved, private and
//!   friends-only Cinema lists, and claims on invite cards that have not started;
//! * the member's data exports end with the account (SEC-AUD-118): a ready package expires
//!   now (the lapsed sweep deletes the object), an unbuilt one fails.
//!
//! What the member contributed for others stays under "Deleted User" (D-029, D-572):
//! messages, reactions, poll votes, Cinema and Library reviews, ratings and comments, and
//! public lists. A member who wants those gone uses the bulk self-delete first (D-324).
//!
//! Everything runs in one transaction; [`delete_account_in`] runs inside the caller's (a staff
//! erasure run commits it with its audit row, SEC-AUD-116).

use sqlx::{PgConnection, PgPool, Row};

use crate::DbResult;

/// Days a deleted account's username stays reserved.
pub const USERNAME_HOLD_DAYS: i32 = 30;

/// Who is deleting the account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeletedBy {
    /// The member, self-service: the account must be active.
    Member,
    /// A staff erasure (D-1104): every state except `deleted`. A ban that exists only as the account's
    /// state is written to `person_bans` (id `ban_id`, by `actor_id`) before the state changes, so the
    /// Person stays refused at registration.
    Staff { actor_id: i64, ban_id: i64 },
}

/// What the caller needs to tell clients and clean up media afterwards.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeletionReport {
    /// Servers the account was a member of (it left them).
    pub guilds_left: Vec<i64>,
    /// Friends the account had (their relationship rows are gone).
    pub friends: Vec<i64>,
    /// Users that had a pending or blocked relationship with the account.
    pub other_relations: Vec<i64>,
    /// Invite credits that were forfeited.
    pub credits_forfeited: i32,
    /// Open platform invites that were revoked.
    pub invites_revoked: i32,
    /// Avatar key before the scrub, for the media pipeline to delete.
    pub avatar_key: Option<String>,
    /// Banner key before the scrub.
    pub banner_key: Option<String>,
    /// Object keys (`avatars/<user>/<hash>`) of the profile page pictures the account had (K-17), for
    /// the media pipeline to delete.
    pub profile_media_keys: Vec<String>,
    /// Storage mounts (user-owned buckets) that were soft-deleted with their sealed secrets wiped
    /// (BYOS-LEG-001). The objects stay in the member's own bucket.
    pub mounts_erased: i64,
    /// Discord bridge (BRG-UI-001): webhook messages queued for deletion on Discord.
    pub bridge_deletions_queued: i64,
    /// D-617: personal-state rows deleted (Cinema and reading progress, bookmarks, notes, loot tables, saved and
    /// private lists, claims on invite cards that had not started).
    pub personal_rows_deleted: i64,
    /// SEC-AUD-118: ready data exports set to expire now.
    pub exports_expired: i64,
    /// The archived address was verified, so it refuses a new registration while a ban is in force (D-1104).
    pub email_verified: bool,
}

/// Why a deletion did not happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Blocked {
    /// The account does not exist, is already deleted, or (self-service) is not active.
    NotActive,
    /// The account owns servers; ownership must be transferred or the servers deleted first.
    OwnsGuilds(Vec<i64>),
    /// An appointment is active (D-194): leave the Staff Server first.
    Staff,
    /// The account owns the Staff Server, i.e. it is the platform Owner (D-194).
    Owner,
}

/// Delete (scrub) account `id` in its own transaction.
pub async fn delete_account(
    pool: &PgPool,
    id: i64,
    credit_ledger_id: i64,
) -> DbResult<Result<DeletionReport, Blocked>> {
    let mut tx = pool.begin().await?;
    let out = delete_account_in(&mut tx, id, credit_ledger_id, DeletedBy::Member).await?;
    // A refused deletion changed nothing; dropping the transaction rolls it back.
    if out.is_ok() {
        tx.commit().await?;
    }
    Ok(out)
}

/// Delete (scrub) account `id` inside the caller's transaction (SEC-AUD-116: a staff erasure run commits the
/// scrub together with its audit row). Nothing is committed here; on a `Blocked` answer the caller rolls back.
pub async fn delete_account_in(
    tx: &mut PgConnection,
    id: i64,
    credit_ledger_id: i64,
    by: DeletedBy,
) -> DbResult<Result<DeletionReport, Blocked>> {
    let Some(row) = sqlx::query(
        "SELECT state::text AS state, username::text AS username, email::text AS email, \
         display_name, avatar_key, banner_key, person_id, \
         email_verified_at IS NOT NULL AS email_verified \
         FROM accounts WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(Err(Blocked::NotActive));
    };
    let state: String = row.try_get("state")?;
    let erasable = match by {
        DeletedBy::Member => state == "active",
        DeletedBy::Staff { .. } => state != "deleted",
    };
    if !erasable {
        return Ok(Err(Blocked::NotActive));
    }
    // D-194: staff and the Owner cannot delete their own account (nor be erased while appointed).
    let is_owner: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM guilds WHERE is_staff_guild AND owner_id = $1)",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if is_owner {
        return Ok(Err(Blocked::Owner));
    }
    let is_staff: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM staff_appointments WHERE account_id = $1 AND revoked_at IS NULL)",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if is_staff {
        return Ok(Err(Blocked::Staff));
    }
    let owned: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM guilds WHERE owner_id = $1 AND deleted_at IS NULL ORDER BY id",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    if !owned.is_empty() {
        return Ok(Err(Blocked::OwnsGuilds(owned)));
    }

    let mut report = DeletionReport {
        avatar_key: row.try_get("avatar_key")?,
        banner_key: row.try_get("banner_key")?,
        ..DeletionReport::default()
    };
    let username: String = row.try_get("username")?;
    let email: String = row.try_get("email")?;
    let display_name: Option<String> = row.try_get("display_name")?;
    let email_verified: bool = row.try_get("email_verified")?;
    report.email_verified = email_verified;

    // D-1104 (4): a ban held only as the account's state would vanish with the state.
    if let DeletedBy::Staff { actor_id, ban_id } = by
        && state == "platform_banned"
    {
        let person: i64 = row.try_get("person_id")?;
        sqlx::query(
            "INSERT INTO person_bans (id, person_id, category, note, banned_by) \
             SELECT $1::bigint, $2::bigint, 'standard'::ban_category, $3::text, $4::bigint \
             WHERE NOT EXISTS (SELECT 1 FROM person_bans WHERE person_id = $2::bigint AND lifted_at IS NULL) \
             ON CONFLICT DO NOTHING",
        )
        .bind(ban_id)
        .bind(person)
        .bind("Recorded when the banned account was erased (D-1104)")
        .bind(actor_id)
        .execute(&mut *tx)
        .await?;
    }

    report.guilds_left = sqlx::query_scalar(
        "SELECT guild_id FROM guild_members WHERE user_id = $1 ORDER BY guild_id",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    let rels = sqlx::query(
        "SELECT target_id AS other, type FROM relationships WHERE user_id = $1 \
         UNION ALL SELECT user_id AS other, type FROM relationships WHERE target_id = $1",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    for r in &rels {
        let other: i64 = r.try_get("other")?;
        let kind: i16 = r.try_get("type")?;
        // 1 = friend.
        if kind == 1 {
            if !report.friends.contains(&other) {
                report.friends.push(other);
            }
        } else if !report.other_relations.contains(&other) {
            report.other_relations.push(other);
        }
    }

    // Credits and invites first (the ledger is append-only).
    let balance: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(delta), 0)::BIGINT FROM invite_credits_ledger WHERE account_id = $1",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if balance > 0 {
        let forfeit = i32::try_from(balance).unwrap_or(i32::MAX);
        sqlx::query(
            "INSERT INTO invite_credits_ledger (id, account_id, delta, reason) \
             VALUES ($1, $2, $3, 'account_deleted')",
        )
        .bind(credit_ledger_id)
        .bind(id)
        .bind(-forfeit)
        .execute(&mut *tx)
        .await?;
        report.credits_forfeited = forfeit;
    }
    let revoked = sqlx::query(
        "UPDATE platform_invites SET state = 'revoked', revoked_at = now(), updated_at = now() \
         WHERE issuer_account_id = $1 AND state = 'open'",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    report.invites_revoked = i32::try_from(revoked).unwrap_or(i32::MAX);

    // PRF-RNG-001: status rings (and their viewer lists) go before the mounts they may live on are erased.
    crate::rings_dsr::erase_for(&mut *tx, id).await?;

    // BYOS-LEG-001: the member's bucket connections go with the account; the bucket and its objects are theirs.
    report.mounts_erased = crate::storage_legal::erase_for(&mut *tx, id).await?.mounts;
    // BRG-UI-001: the bridge's message-map rows for the member go; the webhook messages are queued.
    let bridge = crate::bridge_dsr::erase_for(&mut *tx, id).await?;
    report.bridge_deletions_queued = i64::try_from(bridge.deletions_queued).unwrap_or(i64::MAX);
    // PRF-SCR-001: scrapbook entries about the member go, and their bucket copies are queued for removal.
    crate::scrapbook_legal::erase_for(&mut *tx, id).await?;

    // Credentials and sessions.
    sqlx::query("UPDATE sessions SET revoked_at = now(), updated_at = now() WHERE account_id = $1 AND revoked_at IS NULL")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    // The revoked session rows stay for the session history, but not the network address, browser
    // string or device name; sign-in attempts lose their address too (N-03, D-318).
    sqlx::query(
        "UPDATE sessions SET ip = NULL, user_agent = NULL, device_label = NULL WHERE account_id = $1",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE login_events SET ip = NULL WHERE account_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    for table in [
        "trusted_devices",
        "mfa_totp",
        "recovery_codes",
        "passkey_credentials",
        "email_tokens",
        "account_known_devices",
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {table} WHERE account_id = $1"
        )))
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    // Tokens of bots the account owned stop working; the bots themselves are staff business.
    sqlx::query(
        "UPDATE bot_tokens SET revoked_at = now() WHERE revoked_at IS NULL AND user_id IN \
         (SELECT bot_user_id FROM applications WHERE owner_id = $1)",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM app_testers WHERE account_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM oauth2_grants WHERE user_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;

    // Customised profile and packages (EXT-PRF, EXT-PKG): the guestbook entries this person wrote or
    // received, the themes they turned on, and versions of theirs still waiting for review.
    sqlx::query("DELETE FROM profile_guestbook WHERE profile_id = $1 OR author_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    // MOD-VCH-001: profile vouches this person gave or received. The accounts row stays, so the foreign key's
    // cascade never fires; the rows go here, in both directions, and the vouched members' counts drop.
    sqlx::query("DELETE FROM profile_vouches WHERE voucher_id = $1 OR vouchee_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    // PRF-PRO-001: the privacy policy (the pending and anonymous notes on this page went with the line above).
    sqlx::query("DELETE FROM profile_privacy WHERE user_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    report.profile_media_keys =
        sqlx::query_scalar("DELETE FROM profile_media WHERE account_id = $1 RETURNING object_key")
            .bind(id)
            .fetch_all(&mut *tx)
            .await?;
    sqlx::query("DELETE FROM package_enablements WHERE scope = 'user' AND scope_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    // Personal module preferences (user-scope feature settings, LNG-USET-036).
    sqlx::query("DELETE FROM feature_enablements WHERE scope = 'user' AND scope_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE package_versions v SET review_state = 'withdrawn' FROM packages p \
         WHERE p.id = v.package_id AND p.author_id = $1 AND v.review_state = 'pending'",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;

    // Relationships, memberships and personal state.
    sqlx::query("DELETE FROM relationships WHERE user_id = $1 OR target_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM user_ignores WHERE user_id = $1 OR target_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM user_notes WHERE user_id = $1 OR target_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    // Group DMs: hand the group to the longest-standing other member, then leave. 1:1 DM
    // rows stay so the other person keeps their history with "Deleted User".
    sqlx::query(
        "UPDATE channels c SET owner_id = (SELECT r.user_id FROM channel_recipients r \
           WHERE r.channel_id = c.id AND r.user_id <> $1 ORDER BY r.created_at, r.user_id LIMIT 1) \
         WHERE c.type = 3 AND c.owner_id = $1",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "DELETE FROM channel_recipients WHERE user_id = $1 AND channel_id IN \
         (SELECT id FROM channels WHERE type = 3)",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM guild_members WHERE user_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    for table in [
        "user_connections",
        "user_presence_prefs",
        "user_privacy",
        "user_settings",
        "user_primary_guilds",
        "notification_settings",
        "channel_notification_overrides",
        "read_states",
        "guild_applications",
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {table} WHERE user_id = $1"
        )))
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }

    // D-617: personal state that only served the member goes; what they contributed for others (messages,
    // reactions, poll votes, Cinema and Library reviews, ratings and comments, public lists) stays under
    // "Deleted User" (D-029, D-572).
    let mut personal = 0u64;
    for sql in [
        "DELETE FROM cinema_progress WHERE user_id = $1",
        "DELETE FROM reading_progress WHERE user_id = $1",
        "DELETE FROM reading_bookmarks WHERE user_id = $1",
        "DELETE FROM scratch_notes WHERE user_id = $1",
        // SEC-AUD-167 (D-650): a bug report is the reporter's own words and, perhaps, their screen: it goes with them.
        "DELETE FROM bug_reports WHERE reporter_id = $1",
        "DELETE FROM loot_tables WHERE owner_user_id = $1",
        // Items cascade.
        "DELETE FROM cinema_lists WHERE owner_id = $1 AND (kind = 'saved' OR visibility IN ('private', 'friends'))",
        // Only claims on cards that have not started; a past card's list is purged by its own job.
        "DELETE FROM invite_card_claims WHERE user_id = $1 \
         AND card_id IN (SELECT id FROM invite_cards WHERE starts_at > now())",
        // D-1060: the rest of what only served the member. Their account row stays, so no cascade fires.
        "DELETE FROM user_birthdays WHERE user_id = $1",
        "DELETE FROM reminders WHERE user_id = $1",
        // Unsent text, whatever its status.
        "DELETE FROM scheduled_messages WHERE author_id = $1",
        "DELETE FROM message_bookmarks WHERE user_id = $1",
        "DELETE FROM push_subscriptions WHERE user_id = $1",
        "DELETE FROM music_favorites WHERE user_id = $1",
        "DELETE FROM music_recent WHERE user_id = $1",
        // Personal playlists only (a server playlist has no owner_user_id); items cascade.
        "DELETE FROM music_playlists WHERE owner_user_id = $1",
        "DELETE FROM reading_follows WHERE user_id = $1",
        // Items cascade. Public lists stay, like public Cinema lists.
        "DELETE FROM reading_lists WHERE owner_id = $1 AND visibility <> 'public'",
        "DELETE FROM tv_favorites WHERE account_id = $1",
        "DELETE FROM tv_reminders WHERE account_id = $1",
        "DELETE FROM thread_members WHERE user_id = $1",
        "DELETE FROM arcade_coming_soon_notify WHERE user_id = $1",
        // "Now watching / reading", read markers and history settings.
        "DELETE FROM cinema_watching WHERE user_id = $1",
        "DELETE FROM cinema_user_state WHERE user_id = $1",
        "DELETE FROM reading_presence WHERE user_id = $1",
        "DELETE FROM reading_notification_state WHERE user_id = $1",
        "DELETE FROM user_patron_notices WHERE user_id = $1",
        // Download history (only the member's own links and limit), live-session tokens and presence.
        "DELETE FROM cinema_downloads WHERE user_id = $1",
        "DELETE FROM reading_downloads WHERE user_id = $1",
        "DELETE FROM activity_proxy_tokens WHERE user_id = $1",
        "DELETE FROM jukebox_listeners WHERE user_id = $1",
    ] {
        personal += sqlx::query(sql)
            .bind(id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
    }
    report.personal_rows_deleted = i64::try_from(personal).unwrap_or(i64::MAX);
    // SEC-AUD-118: an export of the account ends with it. A ready package expires now (the lapsed sweep deletes
    // the object); an unbuilt one fails.
    report.exports_expired = sqlx::query(
        "UPDATE data_exports SET expires_at = now() WHERE user_id = $1 AND state = 'ready'",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?
    .rows_affected()
    .try_into()
    .unwrap_or(i64::MAX);
    sqlx::query(
        "UPDATE data_exports SET state = 'failed', error = 'account deleted' \
         WHERE user_id = $1 AND state IN ('pending', 'building')",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;

    // The archive, then the scrub.
    sqlx::query(
        "INSERT INTO deleted_accounts \
           (account_id, username, email, display_name, username_release_at, credits_forfeited, invites_revoked, \
            email_verified) \
         VALUES ($1, $2, $3, $4, now() + make_interval(days => $5), $6, $7, $8)",
    )
    .bind(id)
    .bind(&username)
    .bind(&email)
    .bind(&display_name)
    .bind(USERNAME_HOLD_DAYS)
    .bind(report.credits_forfeited)
    .bind(report.invites_revoked)
    .bind(email_verified)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE accounts SET state = 'deleted', state_changed_at = now(), updated_at = now(), \
           username = 'deleted.' || $1::text, display_name = 'Deleted User', \
           email = 'deleted.' || $1::text || '@deleted.invalid', email_verified_at = NULL, \
           password_hash = '!', avatar_key = NULL, banner_key = NULL, bio = NULL, pronouns = NULL, \
           accent_color = NULL, avatar_decoration = NULL, profile_effect = NULL, \
           theme_primary = NULL, theme_accent = NULL, profile_doc = '{}'::jsonb \
         WHERE id = $1",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE account_delete_requests SET state = 'completed', resolved_at = now() \
         WHERE account_id = $1 AND state = 'pending'",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    Ok(Ok(report))
}

/// Whether `username` is reserved by an account deleted less than 30 days ago.
pub async fn username_reserved(pool: &PgPool, username: &str) -> DbResult<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM deleted_accounts WHERE username = $1 AND username_release_at > now())",
    )
    .bind(username)
    .fetch_one(pool)
    .await?)
}
