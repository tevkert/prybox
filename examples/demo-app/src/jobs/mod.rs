mod reindex_book;
mod retitle_book;

pub use reindex_book::ReindexBook;
pub use retitle_book::RetitleBook;

// Lets prybox scripts dispatch these jobs by name: `queue.dispatch("RetitleBook", { book: 5, title: ".." })`.
prybox::jobs!();
