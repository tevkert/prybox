//! The test application.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use laravel::Application;
use laravel::foundation::ApplicationBuilder;

/// A fresh test application.
pub fn create() -> Application {
    configure().create()
}

/// The test application's configuration. The tests run on SQLite unless the environment names
/// another database, as CI does with `DB_CONNECTION` and `DATABASE_URL`.
///
/// On SQLite, each test gets a database file of its own. `refresh_database` would lend the tests
/// numbered copies of one file, and hand a copy to the next test while the last one's
/// connections were still closing, so that test sometimes found their write lock at boot.
pub fn configure() -> ApplicationBuilder {
    let mut database = Vec::new();
    if std::env::var_os("DB_CONNECTION").is_none() {
        database.push(("DB_CONNECTION", "sqlite".to_owned()));
        database.push((
            "DATABASE_URL",
            format!("sqlite://{}?mode=rwc", new_database().display()),
        ));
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

/// The folder that holds this run's test databases, in the system's temporary folder.
static RUN: LazyLock<PathBuf> = LazyLock::new(|| {
    let parent = std::env::temp_dir().join("prybox-demo-tests");
    remove_stale_runs(&parent);
    let started = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let run = parent.join(format!("{}-{}", std::process::id(), started.as_nanos()));
    std::fs::create_dir_all(&run).expect("can't create the test databases' folder");
    run
});

/// A path for a test database no other test has used.
fn new_database() -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    RUN.join(format!("{}.sqlite", NEXT.fetch_add(1, Ordering::Relaxed)))
}

/// Remove the databases of runs that finished long ago. A run takes a minute or two, so a folder
/// an hour old belongs to none that's still going.
fn remove_stale_runs(parent: &Path) {
    let Ok(runs) = std::fs::read_dir(parent) else {
        return;
    };
    let stale = |path: &Path| {
        std::fs::metadata(path)
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|modified| modified.elapsed().unwrap_or_default() > Duration::from_secs(60 * 60))
    };
    for run in runs.flatten().map(|entry| entry.path()) {
        if stale(&run) {
            let _ = std::fs::remove_dir_all(&run);
        }
    }
}
