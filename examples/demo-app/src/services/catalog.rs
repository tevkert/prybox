//! A container service found by `prybox::discover!()`, with no prybox attribute on its `impl`.

use std::sync::atomic::{AtomicU64, Ordering};

use laravel::container::{Inject, singleton};
use laravel::db::col;

use super::Library;
use crate::models::Book;

/// How the catalog searches. Not `Serialize` or `Deserialize`, so scripts can't pass or show it.
#[derive(Default)]
pub struct CatalogOptions {
    pub fuzzy: bool,
}

/// A request's book, named like the `Book` model but not one: scripts pass it as JSON.
pub mod dto {
    #[derive(serde::Deserialize)]
    pub struct Book {
        pub title: String,
    }

    impl Book {
        /// Belongs to this `Book`, not the model, so it's no model method.
        pub fn shouted(&self) -> String {
            self.title.to_uppercase()
        }
    }
}

/// A catalog's own value, named like `serde_json::Value` but not `Deserialize`, so scripts can see
/// `Catalog.rank` but can't pass it one. It isn't `Send` either.
pub struct Value(pub std::rc::Rc<u64>);

/// Finds books by title.
#[singleton]
pub struct Catalog {
    searches: AtomicU64,
    options: CatalogOptions,
}

impl Catalog {
    /// How many terms there are, counting the optional ones. Its parameters share names with the
    /// generated glue's own variables, which mustn't clash.
    pub fn tally(&self, args: Vec<String>, app: Option<String>, service: Option<String>) -> usize {
        args.len() + usize::from(app.is_some()) + usize::from(service.is_some())
    }

    /// A rank for `book` by `value`.
    pub fn rank(&self, book: Book, value: Value) -> u64 {
        u64::try_from(book.id).unwrap_or_default() + *value.0
    }

    /// Holds a value that isn't `Send` across an await, so its future isn't `Send` either: scripts
    /// see `Catalog.localCount`, and calling it says why it can't run.
    pub async fn local_count(&self) -> u64 {
        let count = std::rc::Rc::new(1);
        std::future::ready(()).await;
        *count
    }

    /// Unsafe, so `discover!()` leaves it out: a script can't uphold what it requires.
    ///
    /// # Safety
    ///
    /// None needed; it only stands for one that would be.
    pub unsafe fn raw(&self, n: u64) -> u64 {
        n
    }

    /// A preview of a book a request describes: `Catalog.preview({ title: "Dune" })`.
    pub fn preview(&self, book: dto::Book) -> String {
        format!("Preview: {}", book.shouted())
    }

    /// Takes the app mutably, which scripts can't lend, so it's left out.
    pub fn reconfigure(&self, _app: &mut laravel::Application) {}

    /// The books whose title contains `term`, which scripts get as records: `Catalog.matching("u")`.
    pub async fn matching(&self, term: String) -> laravel::Result<Vec<Book>> {
        Book::query()
            .filter(col("title").like(format!("%{term}%")))
            .order_by(Book::id.asc())
            .get()
            .await
    }

    /// Titles containing `term`, at most `limit` of them.
    pub async fn search(&self, term: String, limit: Option<u64>) -> laravel::Result<Vec<String>> {
        self.searches.fetch_add(1, Ordering::SeqCst);
        let books = Book::query()
            .filter(col("title").like(format!("%{term}%")))
            .order_by(Book::id.asc())
            .limit(limit.unwrap_or(10))
            .get()
            .await?;
        Ok(books.into_iter().map(|book| book.title).collect())
    }

    /// How many searches this process ran.
    #[prybox::expose(read_only)]
    pub fn searches(&self) -> u64 {
        self.searches.load(Ordering::SeqCst)
    }

    /// The loans the library made, through another service.
    #[prybox::expose(read_only, name = "loanCount")]
    pub fn library_loans(&self, library: Inject<Library>) -> u64 {
        library.loans()
    }

    /// Other books by `book`'s author, which scripts pass by key or as a record.
    pub async fn same_author(&self, book: Book) -> laravel::Result<Vec<String>> {
        let books = Book::query()
            .filter(Book::user_id.eq(book.user_id) & Book::id.ne(book.id))
            .order_by(Book::id.asc())
            .get()
            .await?;
        Ok(books.into_iter().map(|book| book.title).collect())
    }

    /// Fails with a plain string error.
    pub fn check(&self, title: String) -> Result<(), String> {
        if title.is_empty() {
            Err("a title is required".to_owned())
        } else {
            Ok(())
        }
    }

    /// Returns something scripts can't show.
    pub fn options(&self) -> &CatalogOptions {
        &self.options
    }

    /// Takes something scripts can't pass, so it's left out.
    pub fn configure(&self, options: CatalogOptions) -> bool {
        options.fuzzy
    }

    /// Takes `&mut self`, which a shared service can't do, so it's left out.
    pub fn reset(&mut self) {
        self.searches = AtomicU64::new(0);
    }

    /// Internal, so it's left out.
    pub(crate) fn internal(&self) -> bool {
        self.options.fuzzy
    }

    /// Left out on purpose.
    #[prybox::expose(skip)]
    pub fn hidden(&self) -> bool {
        self.internal()
    }
}
