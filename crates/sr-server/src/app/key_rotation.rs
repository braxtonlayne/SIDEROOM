//! Every value the database holds sealed with `server.secret_key`, and the half of `sr-cli rotate-secret-key`
//! that re-seals the Web Push key, the Discord bridge's tokens and the arcade signing seeds.
//!
//! A rotation may be stopped at any point and run again: each row is read, re-sealed and written by itself, both
//! the new and the previous key open every row (the server accepts both too), and a second pass is harmless. A row
//! that no listed key opens does not stop the others; it is reported, and the command then fails.

use anyhow::Context;
use sqlx::Row;
use sr_db::{PgPool, sealed::SecretBox};
use sr_storage::mounts::SealedSecret;

/// `(table, column)` of every value sealed with the server secret. The drill
/// `rotating_the_secret_key_covers_every_sealed_column` (`crates/sr-cli/tests/drills.rs`) fails on a column of the
/// schema that looks sealed and is not here, and on an entry here that the rotation does not re-seal.
pub const SEALED_COLUMNS: &[(&str, &str)] = &[
    // Re-sealed by `PgAuthRepo::rotate_secret_keys`.
    ("mfa_totp", "secret_enc"),
    // Re-sealed by `PgAppsRepo::rotate_sealed_seeds`.
    ("applications", "interactions_signing_seed_sealed"),
    // Re-sealed by the storage mount rotation in `sr-cli` (removed mounts by [`rotate`]).
    ("storage_mounts", "secret_key_enc"),
    // Re-sealed by [`rotate`].
    ("push_vapid_key", "secret"),
    ("bridges", "bot_token_enc"),
    ("bridge_channel_maps", "webhook_token_enc"),
    ("arcade_signing_keys", "seed_sealed"),
];

/// Associated data of an arcade signing seed (`arcade_signing_keys.seed_sealed`).
pub fn arcade_seed_aad(key_id: i64) -> Vec<u8> {
    let mut aad = b"sideroom/arcade-signing-seed/v1".to_vec();
    aad.extend_from_slice(&key_id.to_be_bytes());
    aad
}

/// Associated data of a bridge's bot token; the same bytes as `sr_bridge::BridgeService::bot_aad`.
pub fn bridge_bot_aad(guild: i64) -> Vec<u8> {
    format!("bridge:bot:{guild}").into_bytes()
}

/// Associated data of a channel map's webhook token; the same bytes as `sr_bridge::BridgeService::webhook_aad`.
pub fn bridge_webhook_aad(map: i64) -> Vec<u8> {
    format!("bridge:webhook:{map}").into_bytes()
}

/// The server's Web Push key at start: read from the database (with the current or a previous key), or made and
/// sealed on first use.
pub async fn load_vapid(
    pool: &PgPool,
    current: &[u8; 32],
    previous: &[[u8; 32]],
) -> anyhow::Result<sr_push::VapidKey> {
    let store = crate::push_pg::PgPushStore::new(pool.clone());
    sr_push::load_or_create_vapid(&store, current, previous)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))
}

/// What [`rotate`] did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Rotated {
    pub vapid_keys: u64,
    pub bot_tokens: u64,
    pub webhook_tokens: u64,
    pub signing_seeds: u64,
    /// Rows left as they were, each named by table and id. Never a value.
    pub failed: Vec<String>,
}

/// Re-seal the Web Push key, the bridge tokens and the arcade signing seeds under `current`.
pub async fn rotate(
    pool: &PgPool,
    current: [u8; 32],
    previous: Vec<[u8; 32]>,
) -> anyhow::Result<Rotated> {
    let secrets = SecretBox::new(current).with_previous_keys(previous.clone());
    let mut done = Rotated::default();

    // Each write names the old blob, so a value changed meanwhile is not overwritten with a stale one.
    let vapid: Option<Vec<u8>> = sqlx::query_scalar("SELECT secret FROM push_vapid_key")
        .fetch_optional(pool)
        .await
        .context("reading the Web Push key")?;
    if let Some(old) = vapid {
        match sr_push::store::reseal(&current, &previous, b"vapid", &old) {
            Ok(new) => {
                let n = sqlx::query("UPDATE push_vapid_key SET secret = $1 WHERE secret = $2")
                    .bind(new)
                    .bind(old)
                    .execute(pool)
                    .await
                    .context("saving the Web Push key")?
                    .rows_affected();
                count(n, &mut done.vapid_keys, &mut done.failed, || {
                    "push_vapid_key".to_owned()
                });
            }
            Err(_) => done.failed.push("push_vapid_key".to_owned()),
        }
    }

    let bots = sqlx::query("SELECT guild_id, bot_token_enc FROM bridges")
        .fetch_all(pool)
        .await
        .context("reading the bridge bot tokens")?;
    for r in &bots {
        let guild: i64 = r.try_get("guild_id")?;
        let old: Vec<u8> = r.try_get("bot_token_enc")?;
        let name = || format!("bridges.bot_token_enc of server {guild}");
        let Some(new) = reseal(&secrets, &bridge_bot_aad(guild), &old) else {
            done.failed.push(name());
            continue;
        };
        let n = sqlx::query(
            "UPDATE bridges SET bot_token_enc = $2 WHERE guild_id = $1 AND bot_token_enc = $3",
        )
        .bind(guild)
        .bind(new)
        .bind(old)
        .execute(pool)
        .await
        .context("saving a bridge bot token")?
        .rows_affected();
        count(n, &mut done.bot_tokens, &mut done.failed, name);
    }

    let hooks = sqlx::query(
        "SELECT id, webhook_token_enc FROM bridge_channel_maps WHERE webhook_token_enc IS NOT NULL",
    )
    .fetch_all(pool)
    .await
    .context("reading the bridge webhook tokens")?;
    for r in &hooks {
        let id: i64 = r.try_get("id")?;
        let old: Vec<u8> = r.try_get("webhook_token_enc")?;
        let name = || format!("bridge_channel_maps.webhook_token_enc of map {id}");
        let Some(new) = reseal(&secrets, &bridge_webhook_aad(id), &old) else {
            done.failed.push(name());
            continue;
        };
        let n = sqlx::query(
            "UPDATE bridge_channel_maps SET webhook_token_enc = $2 WHERE id = $1 AND webhook_token_enc = $3",
        )
        .bind(id)
        .bind(new)
        .bind(old)
        .execute(pool)
        .await
        .context("saving a bridge webhook token")?
        .rows_affected();
        count(n, &mut done.webhook_tokens, &mut done.failed, name);
    }

    let seeds = sqlx::query(
        "SELECT id, seed_sealed, retired_at IS NOT NULL AS retired FROM arcade_signing_keys",
    )
    .fetch_all(pool)
    .await
    .context("reading the arcade signing seeds")?;
    for r in &seeds {
        let id: i64 = r.try_get("id")?;
        let old: Vec<u8> = r.try_get("seed_sealed")?;
        let retired: bool = r.try_get("retired")?;
        let name = || format!("arcade_signing_keys.seed_sealed of key {id}");
        let Some(new) = reseal(&secrets, &arcade_seed_aad(id), &old) else {
            // A retired key never signs again and its signatures verify with the public half.
            if retired {
                tracing::warn!(key = id, "a retired arcade signing seed does not open; left as it is");
            } else {
                done.failed.push(name());
            }
            continue;
        };
        let n = sqlx::query(
            "UPDATE arcade_signing_keys SET seed_sealed = $2 WHERE id = $1 AND seed_sealed = $3",
        )
        .bind(id)
        .bind(new)
        .bind(old)
        .execute(pool)
        .await
        .context("saving an arcade signing seed")?
        .rows_affected();
        count(n, &mut done.signing_seeds, &mut done.failed, name);
    }

    // Removed mounts keep their sealed secret. Nothing reads it, so one that does not open is left alone.
    let removed = sqlx::query(
        "SELECT id, secret_key_enc FROM storage_mounts WHERE deleted_at IS NOT NULL",
    )
    .fetch_all(pool)
    .await
    .context("reading the removed storage mounts")?;
    for r in &removed {
        let id: i64 = r.try_get("id")?;
        let old = SealedSecret::from_bytes(r.try_get("secret_key_enc")?);
        let Ok(new) = old.reseal(&secrets, id) else {
            tracing::warn!(mount = id, "a removed mount's secret does not open; left as it is");
            continue;
        };
        sqlx::query("UPDATE storage_mounts SET secret_key_enc = $2 WHERE id = $1")
            .bind(id)
            .bind(new.as_bytes())
            .execute(pool)
            .await
            .context("saving a removed mount's secret")?;
    }

    Ok(done)
}

fn reseal(secrets: &SecretBox, aad: &[u8], blob: &[u8]) -> Option<Vec<u8>> {
    let plain = secrets.open(aad, blob).ok()?;
    secrets.seal(aad, &plain).ok()
}

/// Count a saved row; a row that changed between the read and the write is reported, to be run again.
fn count(rows: u64, saved: &mut u64, failed: &mut Vec<String>, name: impl Fn() -> String) {
    if rows == 1 {
        *saved += 1;
    } else {
        failed.push(format!("{} (changed while rotating)", name()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_resealed_value_opens_under_the_new_key_alone_and_a_second_pass_is_harmless() {
        let old = SecretBox::new([1; 32]).seal(b"a", b"token").unwrap();
        let rotating = SecretBox::new([2; 32]).with_previous_keys(vec![[1; 32]]);
        let once = reseal(&rotating, b"a", &old).unwrap();
        let twice = reseal(&rotating, b"a", &once).unwrap();
        assert_eq!(SecretBox::new([2; 32]).open(b"a", &twice).unwrap(), b"token");
        assert!(reseal(&SecretBox::new([3; 32]), b"a", &old).is_none());
    }
}
