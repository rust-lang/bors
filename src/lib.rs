#![allow(async_fn_in_trait)]
#![allow(clippy::large_enum_variant)]
#![allow(clippy::result_large_err)]

//! This is the library of the bors bot.
mod bors;
mod config;
mod database;
mod ec2;
mod github;
mod permissions;
pub mod server;
mod templates;
mod utils;
mod zulip;

pub use self::bors::process::{BorsProcess, create_bors_process};
pub use bors::{
    BorsContext, CommandParser, Git, RepositoryStore, event::BorsGlobalEvent,
    event::BorsRepositoryEvent,
};
pub use database::{PgDbClient, TreeState};
pub use ec2::Ec2Context;
pub use github::{
    AppError, OAuthClient, OAuthConfig, WebhookSecret, api::create_github_client,
    api::load_repositories,
};
pub use permissions::TeamApiClient;
pub use server::ServerState;
pub use server::create_app;
pub use zulip::ZulipClient;

/// This migrator serves for including a single place in the test code that stores all migrations
/// loaded from disk. All sqlx tests should then reference it using
/// `#[sqlx::test(migrator = "crate::MIGRATOR"]`.
///
/// This makes tests much faster to rebuild, otherwise each test would load the migrations and
/// crucially include their copy in the source code for each test, which bloats the binary and
/// makes compilation slower.
#[cfg(test)]
static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!();

mod build_info;
#[cfg(test)]
mod tests;
