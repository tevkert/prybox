//! A small API, which prybox scripts can call in-process: `await app.get("/api/books")`.

use laravel::auth::Authenticated;
use laravel::http::{Created, Json};
use laravel::routing::Router;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::models::{Book, User};

/// The API routes, under `/api`.
pub fn api(route: &mut Router) {
    route.get("/books", index);
    route.get("/me", me);
    route.post("/books", store);
    route.get("/books/reindex", reindex);
}

/// Count a reindex of every book: a GET that writes, as some apps' routes do.
async fn reindex() -> laravel::Result<Json<Value>> {
    let updated = laravel::db::query!("UPDATE books SET reindex_count = reindex_count + 1")
        .update()
        .await?;
    Ok(Json(json!({ "updated": updated })))
}

/// Every book's title.
async fn index() -> laravel::Result<Json<Value>> {
    let books = Book::query().order_by(Book::id.asc()).get().await?;
    Ok(Json(json!(
        books.into_iter().map(|book| book.title).collect::<Vec<_>>()
    )))
}

/// The signed-in user.
async fn me(user: Authenticated<User>) -> Json<Value> {
    Json(json!({ "id": user.id, "name": user.name }))
}

#[derive(Deserialize, laravel::validation::Validate)]
struct NewBook {
    title: String,
    pages: Option<i64>,
}

/// Add a book for the signed-in user.
async fn store(user: Authenticated<User>, Json(book): Json<NewBook>) -> laravel::Result<Created<Value>> {
    if book.title.trim().is_empty() {
        return Err(laravel::Error::msg("a title is required"));
    }
    let created = Book::create()
        .user_id(user.id)
        .title(book.title)
        .pages(book.pages.unwrap_or(0))
        .await?;
    Ok(Created(json!({ "id": created.id, "title": created.title })))
}
