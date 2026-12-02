//! The demo's notifications. Scripts send them by name, through `prybox::discover!()`:
//! `notify(user, "ReadingReminder", { book: 5 })`.

use laravel::mail::{Mailable, Message};
use laravel::notification::{Mail, Notification, ToMail};
use laravel::queue::Queueable;

use crate::models::{Book, User};

/// A nudge to finish a book.
#[derive(Queueable)]
pub struct ReadingReminder {
    pub book: Book,
}

impl Notification<User> for ReadingReminder {
    type Channels = Mail;
}

impl ToMail<User> for ReadingReminder {
    fn mail(&self, user: &User) -> laravel::Result<impl Mailable> {
        Ok(Message::new()
            .subject(format!("Still reading {}?", self.book.title))
            .text(format!("Hi {}, how is {} going?", user.name, self.book.title)))
    }
}
