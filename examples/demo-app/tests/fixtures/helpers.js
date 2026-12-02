// Loaded with `pry -i tests/fixtures/helpers.js`.
const greeting = "hello";
async function bookTitles() {
  return Books.orderBy("id").pluck("title");
}
