//! Application functions that prybox scripts may call, marked with `#[prybox::expose]`.

mod catalog;
mod library;
pub mod pricing;

pub use catalog::Catalog;
pub use library::Library;

use laravel::db;
use serde::Serialize;

use crate::models::Book;

/// Parse a book again; the demo just counts a page.
#[prybox::expose]
pub async fn reparse_book(id: i64) -> laravel::Result<serde_json::Value> {
    db::query!("UPDATE books SET pages = pages + 1 WHERE id = {id}")
        .update()
        .await?;
    Ok(serde_json::json!({ "reparsed": id }))
}

/// A summary of one book, optionally with its author's name.
#[derive(Serialize)]
pub struct BookSummary {
    pub title: String,
    pub pages: i64,
    pub author: Option<String>,
}

/// Summarize a book.
#[prybox::expose(read_only)]
pub async fn book_summary(id: i64, with_author: Option<bool>) -> laravel::Result<BookSummary> {
    let book = Book::find_or_fail(id).await?;
    let author = if with_author.unwrap_or(false) {
        Some(crate::models::User::find_or_fail(book.user_id).await?.name)
    } else {
        None
    };
    Ok(BookSummary {
        title: book.title,
        pages: book.pages,
        author,
    })
}

/// A book's title. `book` takes a key or a record.
#[prybox::expose(read_only)]
pub fn title_of(book: Book) -> String {
    book.title
}

/// Greets a user, or nobody.
#[prybox::expose(read_only)]
pub fn greet(user: Option<crate::models::User>) -> String {
    user.map_or_else(|| "Hello, stranger".to_owned(), |user| format!("Hello, {}", user.name))
}

/// A plain (not async) exposed function.
#[prybox::expose(name = "shout", read_only)]
pub fn make_loud(text: String) -> String {
    text.to_uppercase()
}

/// Panics on purpose, to show that a bug in app code doesn't end a prybox session.
#[prybox::expose(read_only)]
pub fn crash(index: usize) -> i64 {
    let list: Vec<i64> = Vec::new();
    list[index]
}
