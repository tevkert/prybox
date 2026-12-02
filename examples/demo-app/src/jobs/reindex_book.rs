use laravel::db;
use laravel::queue::{Queueable, job};

/// Rebuild a book's search index entry. The demo counts reindexes in `books.reindex_count`.
#[derive(Queueable)]
pub struct ReindexBook {
    pub book_id: i64,
}

#[job(name = "reindex-book")]
impl ReindexBook {
    async fn handle(self) -> laravel::Result<()> {
        let id = self.book_id;
        db::query!("UPDATE books SET reindex_count = reindex_count + 1 WHERE id = {id}")
            .update()
            .await?;

        Ok(())
    }
}
