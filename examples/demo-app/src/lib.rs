//! A small Laravel for Rust application that demonstrates and tests prybox.

mod app;
mod config;
pub mod config_sections;
mod console;
pub mod events;
pub mod http;
pub mod jobs;
pub mod models;
pub mod notifications;
pub mod services;
pub mod testing;

pub use app::{configure, prybox};

// Lets prybox scripts call the app's services and send its events and notifications.
prybox::discover!();
