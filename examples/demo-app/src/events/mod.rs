//! The demo's events and their listeners. Scripts dispatch them by name, through
//! `prybox::discover!()`: `events.dispatch("BookPublished", { book: 5 })`.

use laravel::event::{Event, listener};
use laravel::queue::Queueable;
use serde::Deserialize;

use crate::models::Book;

/// A book went on sale. It derives `Queueable`, so scripts pass the book by its key.
#[derive(laravel::event::Event, Queueable)]
pub struct BookPublished {
    pub book: Book,
}

/// Stamp the book's publication date.
#[listener]
async fn stamp_publication(event: Event<BookPublished>) -> laravel::Result<()> {
    let mut book = Book::find_or_fail(event.book.id).await?;
    book.update().published_at(laravel::now()).await?;
    Ok(())
}

/// Someone asked for books to be reindexed. A plain `Deserialize` event.
#[derive(Deserialize)]
pub struct ReindexRequested {
    pub book_ids: Vec<i64>,
}

/// Count the reindex on each book.
#[listener]
async fn count_reindex(event: Event<ReindexRequested>) -> laravel::Result<()> {
    for id in &event.book_ids {
        laravel::db::query!("UPDATE books SET reindex_count = reindex_count + 1 WHERE id = {id}")
            .update()
            .await?;
    }
    Ok(())
}

/// An event scripts can't build: it derives neither `Queueable` nor `Deserialize`.
pub struct MaintenanceStarted;

#[listener]
async fn note_maintenance(_event: Event<MaintenanceStarted>) {}
