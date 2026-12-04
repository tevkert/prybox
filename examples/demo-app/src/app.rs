use std::io::Write as _;

use laravel::Application;
use laravel::foundation::ApplicationBuilder;
use prybox::{Prybox, PryboxBuilder};
use serde_json::json;

laravel::db::migrations!(fn migrations = "database/migrations");

/// The application, as `main` and the tests build it.
pub fn configure() -> ApplicationBuilder {
    Application::configure()
        .with_migrations(migrations())
        .with_routing(|routing, _config| {
            routing.api(crate::http::api);
        })
        .with_auth(|auth, _config| {
            auth.session::<laravel::model::Users<crate::models::User>>();
        })
        .with_providers(|providers| {
            providers.add(prybox().build());
        })
}

/// prybox, configured the way this application wants it.
pub fn prybox() -> PryboxBuilder {
    Prybox::configure()
        // `.with_fn` functions sit beside `#[prybox::expose]`d ones (see src/services)...
        .with_read_fn("bookStats", |_app, _args| async move {
            let count = laravel::db::query!("SELECT COUNT(*) FROM books")
                .scalar::<i64>()
                .await?
                .unwrap_or(0);
            Ok(json!({ "books": count }))
        })
        .with_config_value("demo.greeting", |_config| json!("hello from the demo app"))
        // Append every evaluation to an audit log when PRYBOX_AUDIT_LOG names a file...
        .on_audit(|event| {
            let Ok(path) = std::env::var("PRYBOX_AUDIT_LOG") else {
                return;
            };
            if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
                let _ = writeln!(file, "{}", serde_json::to_string(event).unwrap_or_default());
            }
        })
}
