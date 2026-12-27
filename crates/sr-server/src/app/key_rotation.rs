//! Every value the database holds sealed with `server.secret_key`, and the half of `sr-cli rotate-secret-key`
//! that re-seals all of them but the live storage mounts.
//!
//! A rotation may be stopped at any point and run again: each row is read, re-sealed and written by itself, both
//! the new and the previous key open every row (the server accepts both too), and a second pass is harmless. A row
//! that no listed key opens does not stop the others; it is reported, and the command then fails.

use anyhow::Context;
use sqlx::Row;
use sr_db::{PgPool, sealed::SecretBox};

/// `(table, column)` of every value sealed with the server secret. The drill
/// `rotating_the_secret_key_covers_every_sealed_column` (`crates/sr-cli/tests/drills.rs`) fails on a column of the
/// schema that looks sealed and is not here, and on an entry here that the rotation does not re-seal.
pub const SEALED_COLUMNS: &[(&str, &str)] = &[
    // Re-sealed by [`rotate`], like every entry below but the live storage mounts.
    ("mfa_totp", "secret_enc"),
    ("applications", "interactions_signing_seed_sealed"),
    // Live mounts are re-sealed by the storage mount rotation in `sr-cli`.
    ("storage_mounts", "secret_key_enc"),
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

/// Associated data of an application's signing seed; the same bytes as `PgAppsRepo` seals with.
fn app_seed_aad(app: i64) -> Vec<u8> {
    let mut aad = b"sideroom/app-signing-seed/v1".to_vec();
    aad.extend_from_slice(&app.to_be_bytes());
    aad
}

fn totp_aad(account: i64) -> Vec<u8> {
    account.to_be_bytes().to_vec()
}

fn vapid_aad(_: i64) -> Vec<u8> {
    b"vapid".to_vec()
}

/// How one entry of [`SEALED_COLUMNS`] is read and written.
struct Column {
    table: &'static str,
    /// What `id` names, for messages.
    noun: &'static str,
    /// `id`, `blob` and `lenient` of every row. A lenient row is one nothing reads any more (a removed mount, a
    /// retired arcade key): it is re-sealed when it opens and left alone when it does not.
    select: &'static str,
    /// `$1` the new blob, `$2` the id, `$3` the blob that was read, so that a value changed meanwhile is kept.
    update: &'static str,
    aad: fn(i64) -> Vec<u8>,
}

impl Column {
    fn name(&self, id: i64) -> String {
        let column = SEALED_COLUMNS
            .iter()
            .find(|(t, _)| *t == self.table)
            .map_or("", |(_, c)| *c);
        format!("{}.{column} of {} {id}", self.table, self.noun)
    }

    /// The Web Push key has `sr-push`'s own format; everything else is a [`SecretBox`] blob.
    fn is_vapid(&self) -> bool {
        self.table == "push_vapid_key"
    }

    fn opens(&self, id: i64, key: [u8; 32], blob: &[u8]) -> bool {
        if self.is_vapid() {
            sr_push::store::open(&key, &(self.aad)(id), blob).is_ok()
        } else {
            SecretBox::new(key).open(&(self.aad)(id), blob).is_ok()
        }
    }

    fn reseal(
        &self,
        id: i64,
        current: [u8; 32],
        previous: &[[u8; 32]],
        blob: &[u8],
    ) -> Option<Vec<u8>> {
        if self.is_vapid() {
            sr_push::store::reseal(&current, previous, &(self.aad)(id), blob).ok()
        } else {
            let secrets = SecretBox::new(current).with_previous_keys(previous.to_vec());
            reseal(&secrets, &(self.aad)(id), blob)
        }
    }
}

const COLUMNS: &[Column] = &[
    Column {
        table: "mfa_totp",
        noun: "account",
        select: "SELECT account_id AS id, secret_enc AS blob, FALSE AS lenient FROM mfa_totp",
        update: "UPDATE mfa_totp SET secret_enc = $1, updated_at = now() WHERE account_id = $2 AND secret_enc = $3",
        aad: totp_aad,
    },
    Column {
        table: "applications",
        noun: "application",
        select: "SELECT id, interactions_signing_seed_sealed AS blob, FALSE AS lenient FROM applications \
                 WHERE interactions_signing_seed_sealed IS NOT NULL",
        update: "UPDATE applications SET interactions_signing_seed_sealed = $1 \
                 WHERE id = $2 AND interactions_signing_seed_sealed = $3",
        aad: app_seed_aad,
    },
    // Live mounts are re-sealed by the storage mount rotation in `sr-cli`; only removed ones here.
    Column {
        table: "storage_mounts",
        noun: "mount",
        select: "SELECT id, secret_key_enc AS blob, deleted_at IS NOT NULL AS lenient FROM storage_mounts",
        update: "UPDATE storage_mounts SET secret_key_enc = $1 WHERE id = $2 AND secret_key_enc = $3",
        aad: sr_storage::mounts::mount_aad,
    },
    Column {
        table: "push_vapid_key",
        noun: "row",
        select: "SELECT 0::BIGINT AS id, secret AS blob, FALSE AS lenient FROM push_vapid_key",
        update: "UPDATE push_vapid_key SET secret = $1 WHERE $2::BIGINT = 0 AND secret = $3",
        aad: vapid_aad,
    },
    Column {
        table: "bridges",
        noun: "server",
        select: "SELECT guild_id AS id, bot_token_enc AS blob, FALSE AS lenient FROM bridges",
        update: "UPDATE bridges SET bot_token_enc = $1 WHERE guild_id = $2 AND bot_token_enc = $3",
        aad: bridge_bot_aad,
    },
    Column {
        table: "bridge_channel_maps",
        noun: "map",
        select: "SELECT id, webhook_token_enc AS blob, FALSE AS lenient FROM bridge_channel_maps \
                 WHERE webhook_token_enc IS NOT NULL",
        update: "UPDATE bridge_channel_maps SET webhook_token_enc = $1 WHERE id = $2 AND webhook_token_enc = $3",
        aad: bridge_webhook_aad,
    },
    Column {
        table: "arcade_signing_keys",
        noun: "key",
        select: "SELECT id, seed_sealed AS blob, retired_at IS NOT NULL AS lenient FROM arcade_signing_keys",
        update: "UPDATE arcade_signing_keys SET seed_sealed = $1 WHERE id = $2 AND seed_sealed = $3",
        aad: arcade_seed_aad,
    },
];

async fn rows(pool: &PgPool, column: &Column) -> anyhow::Result<Vec<(i64, Vec<u8>, bool)>> {
    sqlx::query(column.select)
        .fetch_all(pool)
        .await
        .with_context(|| format!("reading {}", column.table))?
        .iter()
        .map(|r| {
            Ok::<(i64, Vec<u8>, bool), anyhow::Error>((
                r.try_get("id")?,
                r.try_get("blob")?,
                r.try_get("lenient")?,
            ))
        })
        .collect()
}

/// Every sealed value that opens with a previous key and not with `current`, named by table and id. Empty after a
/// finished rotation, unless a server still running with the old key wrote one since.
pub async fn stale(
    pool: &PgPool,
    current: [u8; 32],
    previous: &[[u8; 32]],
) -> anyhow::Result<Vec<String>> {
    let mut found = Vec::new();
    for column in COLUMNS {
        for (id, blob, _) in rows(pool, column).await? {
            if !column.opens(id, current, &blob)
                && previous.iter().any(|k| column.opens(id, *k, &blob))
            {
                found.push(column.name(id));
            }
        }
    }
    Ok(found)
}

/// What [`rotate`] did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Rotated {
    /// Rows re-sealed, per table.
    resealed: Vec<(&'static str, u64)>,
    /// Rows left as they were, each named by table and id. Never a value.
    pub failed: Vec<String>,
}

impl Rotated {
    /// Rows of `table` that were re-sealed.
    pub fn of(&self, table: &str) -> u64 {
        self.resealed
            .iter()
            .find(|(t, _)| *t == table)
            .map_or(0, |(_, n)| *n)
    }
}

/// Re-seal every sealed value under `current`, except live storage mounts (see [`SEALED_COLUMNS`]). One row that
/// does not open never stops the others.
pub async fn rotate(
    pool: &PgPool,
    current: [u8; 32],
    previous: &[[u8; 32]],
) -> anyhow::Result<Rotated> {
    let mut done = Rotated::default();
    for column in COLUMNS {
        let mut saved = 0;
        for (id, old, lenient) in rows(pool, column).await? {
            if column.table == "storage_mounts" && !lenient {
                continue;
            }
            let Some(new) = column.reseal(id, current, previous, &old) else {
                if lenient {
                    tracing::warn!(
                        table = column.table,
                        id,
                        "a sealed value nothing reads does not open; left as it is"
                    );
                } else {
                    done.failed.push(column.name(id));
                }
                continue;
            };
            let written = sqlx::query(column.update)
                .bind(new)
                .bind(id)
                .bind(old)
                .execute(pool)
                .await
                .with_context(|| format!("saving {}", column.name(id)))?
                .rows_affected();
            if written == 1 {
                saved += 1;
            } else {
                done.failed
                    .push(format!("{} (changed while rotating)", column.name(id)));
            }
        }
        done.resealed.push((column.table, saved));
    }
    Ok(done)
}

fn reseal(secrets: &SecretBox, aad: &[u8], blob: &[u8]) -> Option<Vec<u8>> {
    let plain = secrets.open(aad, blob).ok()?;
    secrets.seal(aad, &plain).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_sealed_column_has_a_way_to_be_rotated() {
        let listed: Vec<_> = SEALED_COLUMNS.iter().map(|(t, _)| *t).collect();
        let handled: Vec<_> = COLUMNS.iter().map(|c| c.table).collect();
        assert_eq!(listed, handled);
    }

    #[test]
    fn a_resealed_value_opens_under_the_new_key_alone_and_a_second_pass_is_harmless() {
        let old = SecretBox::new([1; 32]).seal(b"a", b"token").unwrap();
        let rotating = SecretBox::new([2; 32]).with_previous_keys(vec![[1; 32]]);
        let once = reseal(&rotating, b"a", &old).unwrap();
        let twice = reseal(&rotating, b"a", &once).unwrap();
        assert_eq!(
            SecretBox::new([2; 32]).open(b"a", &twice).unwrap(),
            b"token"
        );
        assert!(reseal(&SecretBox::new([3; 32]), b"a", &old).is_none());
    }
}
