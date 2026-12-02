use laravel::queue::{Queueable, job};

use crate::models::Book;

/// Give a book a new title. It holds the whole `Book`: the queue stores its key, and scripts
/// dispatch it with the key, as in `queue.dispatchSync("RetitleBook", { book: 5, title: "Dune" })`.
#[derive(Queueable)]
pub struct RetitleBook {
    pub book: Book,
    pub title: String,
}

#[job]
impl RetitleBook {
    async fn handle(self) -> laravel::Result<()> {
        let mut book = self.book;
        book.update().title(self.title).await?;

        Ok(())
    }
}
