// Loaded with `pry -i tests/fixtures/helpers.js`.
const greeting = "hello";
async function bookTitles() {
  return db.books.orderBy("id").pluck("title");
}
