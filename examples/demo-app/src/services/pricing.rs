//! A service built by a factory function, which `prybox::discover!()` finds by its return type.

use laravel::container::singleton;

/// Prices for printing a book.
pub struct Pricing {
    per_page: f64,
}

#[singleton]
async fn pricing() -> laravel::Result<Pricing> {
    Ok(Pricing { per_page: 0.05 })
}

impl Pricing {
    /// What printing `pages` pages costs.
    pub fn quote(&self, pages: i64) -> f64 {
        #[allow(clippy::cast_precision_loss)]
        let pages = pages as f64;
        (pages * self.per_page * 100.0).round() / 100.0
    }

    /// The currency prices are in; exposed because it's marked.
    #[prybox::expose(read_only)]
    pub fn currency() -> String {
        "EUR".to_owned()
    }
}
