//! The test application.

use laravel::Application;
use laravel::foundation::ApplicationBuilder;

/// A fresh test application.
pub fn create() -> Application {
    configure().create()
}

/// The test application's configuration. The tests run on SQLite unless the environment names
/// another database, as CI does with `DB_CONNECTION` and `DATABASE_URL`.
pub fn configure() -> ApplicationBuilder {
    let mut database = Vec::new();
    if std::env::var_os("DB_CONNECTION").is_none() {
        database.push(("DB_CONNECTION", "sqlite"));
        database.push(("DATABASE_URL", "sqlite://storage/app/database.sqlite?mode=rwc"));
    }
    crate::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs(database)
        .with_envs([
            ("APP_NAME", "prybox demo"),
            ("APP_ENV", "testing"),
            ("APP_DEBUG", "true"),
            ("BCRYPT_ROUNDS", "4"),
            ("CACHE_STORE", "database"),
            ("QUEUE_CONNECTION", "database"),
            ("SESSION_DRIVER", "memory"),
            ("MAIL_MAILER", "log"),
            ("OTEL_SDK_DISABLED", "true"),
            ("REPORTING_DATABASE_URL", "sqlite::memory:"),
            ("ARCHIVE_DATABASE_URL", "sqlite::memory:"),
            ("PAYMENTS_API_KEY", "sk_test_123"),
        ])
        .refresh_database()
}
