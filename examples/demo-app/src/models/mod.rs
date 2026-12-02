mod book;
mod event;
mod user;

pub use book::{Book, BookFactory};
pub use event::Event;
pub use user::{User, UserFactory};

// Lets prybox scripts use these models: `User.where(..).with("books").get()`, `User.create({..})`.
prybox::models!();
