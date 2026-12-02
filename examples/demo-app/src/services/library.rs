//! A container service whose methods scripts call as `Library.lend(1)`.

use std::sync::atomic::{AtomicU64, Ordering};

use laravel::Application;
use laravel::container::singleton;

use crate::models::Book;

/// The library's lending desk: one instance, shared by the container.
#[singleton]
pub struct Library {
    loans: AtomicU64,
}

#[prybox::expose]
impl Library {
    /// Lend a book, returning its title.
    pub async fn lend(&self, book_id: i64) -> laravel::Result<String> {
        let book = Book::find_or_fail(book_id).await?;
        self.loans.fetch_add(1, Ordering::SeqCst);
        Ok(book.title)
    }

    /// How many books this process has lent.
    #[prybox::expose(read_only)]
    pub fn loans(&self) -> u64 {
        self.loans.load(Ordering::SeqCst)
    }

    /// The app's name, from its configuration.
    #[prybox::expose(read_only, name = "branch")]
    pub fn branch_name(&self, app: &Application, suffix: Option<String>) -> String {
        format!("{}{}", app.config().app.name, suffix.unwrap_or_default())
    }

    /// Only test builds of the library have it, so scripts in other builds don't see it.
    #[cfg(test)]
    pub fn test_only(&self) -> bool {
        true
    }

    /// The most books one member may borrow; an associated function, exposed because it's marked.
    #[prybox::expose(read_only)]
    pub fn limit() -> u64 {
        5
    }

    /// Reset the counter. Left out of scripts.
    #[prybox::expose(skip)]
    pub fn reset(&self, _reason: &str) {
        self.loans.store(0, Ordering::SeqCst);
    }

    /// Not public, so not exposed.
    #[allow(dead_code)]
    fn internal(&self) {}
}
