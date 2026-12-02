//! The demo's configuration: a second database connection, `reporting`, beside the default one.

use laravel::config::database::{ConnectionConfig, Database};
use laravel::config::{self, Env};

#[config::section]
fn database(env: &Env) -> Database {
    let mut database = Database::from_env(env);
    // Tests give each application its own in-memory database, which needs a single connection...
    let url = env
        .get::<String>("REPORTING_DATABASE_URL")
        .unwrap_or_else(|| "sqlite://storage/app/reporting.sqlite?mode=rwc".into());
    let mut reporting = ConnectionConfig::new(url.clone());
    if url.contains(":memory:") {
        reporting.max_connections = 1;
    }
    database.add_connection("reporting", reporting);
    // The tests' third connection, which no model uses...
    if let Some(url) = env.get::<String>("ARCHIVE_DATABASE_URL") {
        let mut archive = ConnectionConfig::new(url);
        archive.max_connections = 1;
        database.add_connection("archive", archive);
    }
    database
}
