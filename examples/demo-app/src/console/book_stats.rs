use laravel::console::{Console, command};
use laravel::db;

/// Print how many books there are.
#[command("books:stats")]
pub async fn book_stats(console: &mut Console) -> laravel::Result<()> {
    let count = db::query!("SELECT COUNT(*) FROM books")
        .scalar::<i64>()
        .await?
        .unwrap_or(0);
    console.line(format!("books: {count}"));

    Ok(())
}
