//! The test application.

use laravel::Application;
use laravel::foundation::ApplicationBuilder;

/// A fresh test application.
pub fn create() -> Application {
    configure().create()
}

/// The test application's configuration.
pub fn configure() -> ApplicationBuilder {
    crate::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([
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
