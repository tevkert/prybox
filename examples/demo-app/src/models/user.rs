use laravel::auth::{Authenticatable, RememberToken};
use laravel::db::Condition;
use laravel::hash::PasswordHash;
use laravel::model::{Faker, HasMany, IntoCreate, create, factory, model};
use laravel::time::Timestamp;

use super::Book;

#[model]
#[derive(Authenticatable)]
pub struct User {
    pub id: i64,
    pub name: String,
    pub email: String,
    #[serde(skip)]
    pub password: PasswordHash,
    /// Private, so `discover!()` leaves it out: the crate root can't reach it.
    #[serde(skip)]
    remember_token: Option<RememberToken>,
    #[default]
    pub is_admin: bool,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    #[has_many]
    pub books: HasMany<Book>,
}

impl User {
    /// Administrators: `User.admins()` in prybox.
    pub fn admins() -> Condition {
        User::is_admin.eq(true)
    }

    /// A scope only test builds of the library have, which `discover!()` leaves out.
    #[cfg(test)]
    pub fn testing_only() -> Condition {
        User::is_admin.eq(false)
    }

    /// The name to show: `user.displayName()` in prybox.
    #[prybox::expose(read_only)]
    pub fn display_name(&self) -> String {
        if self.is_admin {
            format!("{} (admin)", self.name)
        } else {
            self.name.clone()
        }
    }

    /// Make the user an administrator, through the model's update.
    pub async fn promote(&mut self) -> laravel::Result<()> {
        self.update().is_admin(true).await?;
        Ok(())
    }

    /// Whether the user wrote `book`, which scripts pass by key or as a record.
    #[prybox::expose(read_only)]
    pub fn wrote(&self, book: Book) -> bool {
        book.user_id == self.id
    }

    /// Whether `other` is this user: `user.sameAs(other)`, with another record or its key.
    #[prybox::expose(read_only)]
    pub fn same_as(&self, other: Self) -> bool {
        self.id == other.id
    }

    /// The user with this email, if any: `User.byEmail(..)` in prybox.
    #[prybox::expose(read_only)]
    pub async fn by_email(email: String) -> laravel::Result<Option<User>> {
        User::query().filter(User::email.eq(email)).first().await
    }
}

#[factory(User)]
pub struct UserFactory;

impl UserFactory {
    fn definition(fake: &mut Faker) -> impl IntoCreate<User> {
        create!(User {
            name: fake.name(),
            email: fake.unique().email(),
            password: "password",
        })
    }

    /// An administrator.
    pub fn admin(self) -> Self {
        self.state(|user, _| user.is_admin(true))
    }

    /// A user with a given name. It takes an argument, so prybox scripts can't chain it; pass
    /// `{ name: ".." }` to `create(..)` instead.
    pub fn named(self, name: impl Into<String>) -> Self {
        let name = name.into();
        self.state(move |user, _| user.name(&name))
    }
}

impl laravel::notification::ReceivesMail for User {
    fn mail_address(&self) -> Option<laravel::mail::Address> {
        Some(laravel::mail::Address::new(&self.email))
    }
}
