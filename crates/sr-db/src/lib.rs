//! sr-db: Postgres access, migrations, job queue, transaction helpers.
//! See docs/02-architecture.md section 3 and docs/04-data-model.md.
//!
//! Queries are runtime-checked (`sqlx::query`), not compile-time macros, so the
//! crate builds without a live database. DB-backed tests are `#[ignore]` and read
//! `SR_TEST_DATABASE_URL`.

pub mod account_deletion;
pub mod accounts;
pub mod admin_repo;
mod admin_repo_dsr;
mod admin_repo_ext;
pub mod apps_repo;
pub mod auth_repo;
pub mod auth_store;
pub mod bounded;
pub mod bridge_dsr;
pub mod bug_reports;
pub mod cards_repo;
pub mod chat_repo;
pub mod cinema_repo;
pub mod cinema_uploads;
pub mod crash_reports;
pub mod csp_reports;
pub mod data_export;
pub mod directory_repo;
mod error;
mod guild_admin_repo;
pub mod guild_caps;
pub mod hold_guard;
pub mod index_repo;
pub mod ingest_sources_repo;
pub mod invite_join;
pub mod invoice_retention;
pub mod jobs;
pub mod jukebox_repo;
pub mod library_repo;
pub mod library_state_repo;
pub mod lock;
pub mod media_repo;
pub mod member_invites;
pub mod mount_uploads_repo;
pub mod mounts_repo;
pub mod music_lib_repo;
pub mod music_repo;
pub mod partitions;
pub mod payments_repo;
mod pool;
mod previews;
pub mod registration;
pub mod review_repo;
pub mod rich_repo;
pub mod rings_dsr;
pub mod runner;
pub mod scopes_repo;
pub mod scrapbook_legal;
pub mod scrapbook_repo;
pub mod sealed;
pub mod self_delete;
pub mod session_purge;
pub mod settings_repo;
pub mod shelf_access_repo;
pub mod shelf_repo;
pub mod social_repo;
pub mod storage_figures;
pub mod storage_legal;
pub mod testing;
pub mod thread_repo;
pub mod tool_rooms_repo;
mod tx;

pub use error::{DbError, DbResult};
pub use pool::{
    DbConfig, Health, MigrationStatus, connect, health_check, migrate, migration_status,
};
pub use tx::{BoxFuture, with_tx};

pub use sqlx::{PgPool, Postgres, Transaction};
