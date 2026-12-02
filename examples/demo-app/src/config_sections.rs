//! The demo's own configuration section, which `prybox::discover!()` shows in `config("payments")`.

use laravel::config::Section;

/// Settings for taking payments.
#[derive(Debug, Clone, Section)]
pub struct PaymentsConfig {
    #[env("PAYMENTS_PROVIDER", default = "stripe")]
    pub provider: String,
    #[env("PAYMENTS_API_KEY")]
    pub api_key: Option<String>,
    #[env("PAYMENTS_WEBHOOK_URL", default = "https://hooks:s3cret@payments.example.com/in")]
    pub webhook_url: String,
    #[env("PAYMENTS_RETRIES", default = 3)]
    pub retries: u32,
}
