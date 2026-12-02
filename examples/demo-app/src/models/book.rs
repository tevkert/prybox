use laravel::db::{Builder, Condition};
use laravel::model::{BelongsTo, Draft, Faker, Hooks, IntoCreate, create, factory, model};
use laravel::time::Timestamp;

use super::User;

#[model(hooks)]
pub struct Book {
    pub id: i64,
    pub user_id: i64,
    pub title: String,
    pub isbn: Option<String>,
    #[default]
    pub pages: i64,
    #[default]
    pub reindex_count: i64,
    pub published_at: Option<Timestamp>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    #[belongs_to]
    pub user: BelongsTo<User>,
}

impl Book {
    /// Books over 500 pages: `Book.long()` in prybox.
    pub fn long() -> Condition {
        Book::pages.gt(500)
    }

    /// Books with a publication date: `Book.published()` in prybox.
    pub fn published() -> Condition {
        Book::published_at.is_not_null()
    }

    /// Newest first: `Book.newest()` in prybox.
    pub fn newest(query: Builder<Book>) -> Builder<Book> {
        query.order_by(Book::id.desc())
    }
}

impl Hooks for Book {
    /// Titles are stored trimmed.
    async fn creating(draft: &mut Draft<Self>) -> laravel::Result<()> {
        if let Some(title) = draft.get(Book::title) {
            let trimmed = title.trim().to_owned();
            draft.set(Book::title, trimmed);
        }
        Ok(())
    }

    /// A locked book can't be deleted, and its author hears about any other: an effect outside
    /// the database, which a dry run records instead of sending.
    async fn deleting(&self) -> laravel::Result<()> {
        laravel::abort_if(self.title == "LOCKED", 409)?;
        if let Some(author) = User::query().find(self.user_id).await? {
            let notice = laravel::mail::Message::new()
                .subject(format!("{} was removed", self.title))
                .text("Your book is no longer listed.");
            laravel::mail::to(author.email.as_str()).send(notice).await?;
        }
        Ok(())
    }
}

#[factory(Book)]
pub struct BookFactory;

impl BookFactory {
    fn definition(fake: &mut Faker) -> impl IntoCreate<Book> {
        create!(Book {
            user: User::factory(),
            title: fake.sentence(),
            pages: fake.number(80..=400),
        })
    }

    /// A long book.
    pub fn long(self) -> Self {
        self.state(|book, fake| book.pages(fake.number(800..=1200)))
    }

    /// A published book.
    pub fn published(self) -> Self {
        self.state(|book, _| book.published_at(laravel::now()))
    }
}
