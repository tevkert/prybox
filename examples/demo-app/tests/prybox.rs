//! prybox's integration tests, run against the demo application and a real SQLite database.
//!
//! Each test gets its own application and an isolated copy of the database (`refresh_database`),
//! so the tests run in parallel. Most tests drive prybox the way an agent or a deploy script
//! would, through the console command with `-e ... --json`. Others use the `Session` API that the
//! REPL is built on.

use std::sync::{Arc, Mutex};

use laravel::Application;
use laravel::testing::MakesConsoleRequests as _;
use prybox::{AuditEvent, AuditPhase, Mode, Output, Session, SessionOptions};
use serde_json::{Value as Json, json};

/// Run `pry` with `args`, returning its exit code, stdout, and stderr.
async fn pry(app: &Application, args: &[&str]) -> (u8, String, String) {
    let result = app
        .command_args(std::iter::once("pry").chain(args.iter().copied()))
        .await;
    (
        result.exit_code(),
        result.output().to_owned(),
        result.error_output().to_owned(),
    )
}

/// Run `script` with `--json` (and `extra` flags), returning the exit code and the JSON report:
/// stdout's, either way.
async fn pry_json(app: &Application, script: &str, extra: &[&str]) -> (u8, Json) {
    let mut args = vec!["-e", script, "--json"];
    args.extend_from_slice(extra);
    let (code, stdout, stderr) = pry(app, &args).await;
    let report = stdout.clone();
    let json = serde_json::from_str(report.trim()).unwrap_or_else(|error| {
        panic!("expected one JSON object ({error}), got stdout {stdout:?} and stderr {stderr:?}")
    });
    (code, json)
}

/// The value of a successful `--json` run.
async fn eval(app: &Application, script: &str) -> Json {
    let (code, report) = pry_json(app, script, &[]).await;
    assert_eq!(code, 0, "the script failed: {report}");
    report["result"].clone()
}

/// A SQLite URL for a database file, with forward slashes, which Windows paths need.
fn sqlite_url(file: &std::path::Path) -> String {
    format!("sqlite://{}?mode=rwc", file.display().to_string().replace('\\', "/"))
}

async fn seed(app: &Application) {
    eval(
        app,
        r#"
        const sam = await User.create({ name: "Sam", email: "sam@example.com", password: "secret" });
        const mia = await User.create({ name: "Mia", email: "mia@example.com", password: "secret", is_admin: true });
        await db.books.insert([
            { user_id: sam.id, title: "Dune", pages: 412, isbn: "978-0441013593" },
            { user_id: sam.id, title: "Emma", pages: 300 },
            { user_id: mia.id, title: "Ulysses", pages: 730 },
        ]);
        "#,
    )
    .await;
}

/// Close the default connection's pools before a test ends, waiting until each connection has
/// rolled back and closed. `refresh_database` lends each test a numbered copy of the SQLite
/// database and frees it when the test's application drops, while its connections would still be
/// closing in the background; the next test to take that copy would find their write lock and
/// time out at boot.
async fn close_databases() {
    if let Ok(connection) = laravel::db::default_connection() {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(10), connection.close()).await;
    }
}

async fn book_titles(app: &Application) -> Json {
    eval(app, r#"await db.books.orderBy("id").pluck("title")"#).await
}

// -------------------------------------------------------------------------------------------------
// Headless mode and --json
// -------------------------------------------------------------------------------------------------

#[laravel::test(app = app::testing::create)]
async fn execute_prints_the_last_expression(app: Application) {
    let (code, stdout, stderr) = pry(&app, &["-e", "const answer = 40; answer + 2"]).await;
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(stdout.trim(), "42");

    let (code, stdout, _) = pry(&app, &["-e", "'plain text'"]).await;
    assert_eq!(code, 0);
    assert_eq!(stdout.trim(), "plain text");

    let (code, stdout, _) = pry(&app, &["-e", "let unused = 1"]).await;
    assert_eq!(code, 0);
    assert_eq!(stdout, "", "a statement prints nothing");
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn json_output_has_a_stable_shape(app: Application) {
    let (code, report) = pry_json(
        &app,
        r#"console.log("working", { step: 1 }); ({ answer: 42, list: [1, 2] })"#,
        &[],
    )
    .await;
    assert_eq!(code, 0);
    assert_eq!(report["ok"], json!(true));
    assert_eq!(report["result"], json!({ "answer": 42, "list": [1, 2] }));
    assert_eq!(report["mode"], json!("normal"));
    assert_eq!(report["logs"][0]["level"], json!("log"));
    assert!(report["logs"][0]["message"].as_str().unwrap().starts_with("working"));
    assert!(report["durationMs"].is_u64());
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn errors_go_to_stdout_as_json_with_an_exit_code(app: Application) {
    let (code, stdout, _) = pry(&app, &["-e", "null.boom", "--json"]).await;
    assert_eq!(code, 1);
    let report: Json = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(
        (report["v"].clone(), report["ok"].clone()),
        (json!(1), json!(false)),
        "one envelope on stdout, failure or not"
    );
    assert_eq!(report["error"]["name"], json!("TypeError"));
    assert!(report["error"]["message"].as_str().unwrap().contains("null"));

    let (code, report) = pry_json(&app, "throw new RangeError('custom')", &[]).await;
    assert_eq!(code, 1);
    assert_eq!(report["error"]["name"], json!("RangeError"));
    assert_eq!(report["error"]["message"], json!("custom"));
    assert!(
        report["error"]["stack"].as_str().unwrap().contains("<input>"),
        "the stack points at the script"
    );

    // A failure before the script runs is one envelope too...
    let (code, stdout, _) = pry(&app, &["/no/such/script.js", "--json"]).await;
    assert_eq!(code, 1);
    let report: Json = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(
        (report["phase"].clone(), report["error"]["name"].clone()),
        (json!("setup"), json!("SetupError")),
        "{report}"
    );
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .contains("/no/such/script.js")
    );
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn syntax_errors_fail_cleanly(app: Application) {
    let (code, report) = pry_json(&app, "const = ;", &[]).await;
    assert_eq!(code, 1);
    assert_eq!(report["error"]["name"], json!("SyntaxError"));
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn top_level_await_returns_values(app: Application) {
    assert_eq!(eval(&app, "await Promise.resolve(7) * 6").await, json!(42));
    assert_eq!(eval(&app, "await sleep(5); 'slept'").await, json!("slept"));
    assert_eq!(
        eval(
            &app,
            "const [a, b] = await Promise.all([1, 2].map(async (n) => n * 10)); a + b"
        )
        .await,
        json!(30)
    );
    close_databases().await;
}

// -------------------------------------------------------------------------------------------------
// Table proxies
// -------------------------------------------------------------------------------------------------

#[laravel::test(app = app::testing::create)]
async fn table_proxies_query_fluently(app: Application) {
    seed(&app).await;

    assert_eq!(eval(&app, "await db.books.count()").await, json!(3));
    assert_eq!(
        eval(&app, r#"await db.books.where("pages", ">", 350).count()"#).await,
        json!(2)
    );
    assert_eq!(
        eval(&app, r#"(await db.books.where("title", "Emma").first()).pages"#).await,
        json!(300)
    );
    assert_eq!(
        eval(&app, r#"await db.books.where({ title: "Dune", pages: 412 }).exists()"#).await,
        json!(true)
    );
    assert_eq!(
        eval(&app, r#"await db.books.where("title", "Nope").first()"#).await,
        Json::Null
    );
    assert_eq!(
        eval(
            &app,
            r#"await db.books.orderBy("pages", "desc").limit(2).pluck("title")"#
        )
        .await,
        json!(["Ulysses", "Dune"])
    );
    assert_eq!(
        eval(
            &app,
            r#"await db.books.orderBy("id").offset(1).limit(1).pluck("title")"#
        )
        .await,
        json!(["Emma"])
    );
    assert_eq!(
        eval(&app, r#"await db.books.whereIn("title", ["Dune", "Emma"]).count()"#).await,
        json!(2)
    );
    assert_eq!(
        eval(&app, r#"await db.books.whereIn("title", []).get()"#).await,
        json!([])
    );
    assert_eq!(
        eval(&app, r#"await db.books.whereNotIn("title", ["Dune"]).count()"#).await,
        json!(2)
    );
    assert_eq!(
        eval(&app, r#"await db.books.whereNull("isbn").count()"#).await,
        json!(2)
    );
    assert_eq!(
        eval(&app, r#"await db.books.whereNotNull("isbn").pluck("title")"#).await,
        json!(["Dune"])
    );
    assert_eq!(
        eval(&app, r#"await db.books.where("isbn", null).count()"#).await,
        json!(2)
    );
    assert_eq!(
        eval(&app, r#"await db.books.whereBetween("pages", [300, 500]).count()"#).await,
        json!(2)
    );
    assert_eq!(
        eval(&app, r#"await db.books.whereLike("title", "%ss%").pluck("title")"#).await,
        json!(["Ulysses"])
    );
    assert_eq!(eval(&app, r#"await db.books.sum("pages")"#).await, json!(1442));
    assert_eq!(eval(&app, r#"await db.books.max("pages")"#).await, json!(730));

    let row = eval(
        &app,
        r#"await db.books.select("id", "title").where("title", "Dune").first()"#,
    )
    .await;
    assert_eq!(row.as_object().unwrap().keys().collect::<Vec<_>>(), ["id", "title"]);

    let id = eval(&app, r#"(await db.books.where("title", "Dune").first()).id"#).await;
    assert_eq!(
        eval(&app, &format!("(await db.books.find({id})).title")).await,
        json!("Dune")
    );
    assert_eq!(eval(&app, "await db.books.find(999999)").await, Json::Null);
    assert_eq!(
        eval(&app, "await db.table('books').where('pages', '<', 400).pluck('title')").await,
        json!(["Emma"])
    );

    // A query is immutable, so a base query can be reused...
    assert_eq!(
        eval(&app, r#"const big = db.books.where("pages", ">", 350); [await big.count(), await big.where("title", "Dune").count()]"#).await,
        json!([2, 1])
    );
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn table_proxies_write_with_timestamps_and_guards(app: Application) {
    seed(&app).await;

    let created = eval(
        &app,
        r#"await db.books.create({ user_id: (await db.users.first()).id, title: "Middlemarch" })"#,
    )
    .await;
    assert!(created["id"].is_i64(), "create returns the stored row: {created}");
    assert_eq!(created["pages"], json!(0), "with the database's defaults");
    assert!(created["created_at"].is_string(), "and timestamps filled in");

    assert_eq!(
        eval(
            &app,
            r#"await db.books.where("title", "Middlemarch").update({ pages: 880 })"#
        )
        .await,
        json!(1)
    );
    assert_eq!(
        eval(&app, r#"(await db.books.where("title", "Middlemarch").first()).pages"#).await,
        json!(880)
    );
    assert_eq!(
        eval(
            &app,
            r#"await db.books.where("title", "Middlemarch").increment("pages", 20)"#
        )
        .await,
        json!(1)
    );
    assert_eq!(
        eval(&app, r#"await db.books.where("title", "Middlemarch").value("pages")"#).await,
        json!(900)
    );
    assert_eq!(
        eval(&app, r#"await db.books.where("title", "Middlemarch").delete()"#).await,
        json!(1)
    );
    assert_eq!(eval(&app, "await db.books.count()").await, json!(3));

    // Updating or deleting every row needs an explicit opt-in...
    let (code, report) = pry_json(&app, r#"await db.books.update({ pages: 1 })"#, &[]).await;
    assert_eq!(code, 1);
    assert!(report["error"]["message"].as_str().unwrap().contains("updateAll"));
    let (code, _) = pry_json(&app, "await db.books.delete()", &[]).await;
    assert_eq!(code, 1);
    assert_eq!(eval(&app, "await db.books.updateAll({ pages: 1 })").await, json!(3));
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn unknown_tables_and_columns_get_helpful_errors(app: Application) {
    let (code, report) = pry_json(&app, r#"await db.books.where("titel", "Dune").get()"#, &[]).await;
    assert_eq!(code, 1);
    let message = report["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("no column `titel`") && message.contains("did you mean `title`"),
        "{message}"
    );

    let (code, report) = pry_json(&app, r#"await db.table("bookz").count()"#, &[]).await;
    assert_eq!(code, 1);
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .contains("did you mean `books`")
    );
    close_databases().await;
}

// -------------------------------------------------------------------------------------------------
// SQL injection
// -------------------------------------------------------------------------------------------------

#[laravel::test(app = app::testing::create)]
async fn values_are_bound_as_parameters(app: Application) {
    seed(&app).await;

    // A classic injection payload is just a value that matches nothing...
    assert_eq!(
        eval(&app, r#"await db.books.where("title", "x' OR '1'='1").count()"#).await,
        json!(0)
    );
    assert_eq!(
        eval(
            &app,
            r#"await db.query("select * from books where title = ?", ["x' OR '1'='1"])"#
        )
        .await,
        json!([])
    );
    assert_eq!(
        eval(
            &app,
            r#"await db.scalar("select count(*) from books where pages > ?", [350])"#
        )
        .await,
        json!(2)
    );

    // ...and is stored verbatim when written...
    eval(
        &app,
        r#"await db.books.where("title", "Emma").update({ title: "Robert'); DROP TABLE books;--" })"#,
    )
    .await;
    assert_eq!(
        eval(&app, "await db.books.count()").await,
        json!(3),
        "the table survives"
    );
    assert_eq!(
        eval(
            &app,
            r#"await db.books.where("title", "Robert'); DROP TABLE books;--").count()"#
        )
        .await,
        json!(1)
    );

    // Column names can't smuggle SQL either: they must name a real column...
    let (code, _) = pry_json(&app, r#"await db.books.where("title = 'x' OR 1=1 --", 1).count()"#, &[]).await;
    assert_eq!(code, 1);
    let (code, _) = pry_json(&app, r#"await db.books.orderBy("id; DROP TABLE books").get()"#, &[]).await;
    assert_eq!(code, 1);
    assert_eq!(eval(&app, "await db.books.count()").await, json!(3));

    // ...and identifiers are quoted in the generated SQL...
    let sql = eval(
        &app,
        r#"await db.books.where("title", "Dune").orderBy("id").limit(1).toSql()"#,
    )
    .await;
    let text = sql["sql"].as_str().unwrap();
    assert!(
        (text.contains('?') || text.contains("$1")) && !text.contains("Dune"),
        "the value is a placeholder: {text}"
    );
    close_databases().await;
}

// -------------------------------------------------------------------------------------------------
// Read-only and dry-run
// -------------------------------------------------------------------------------------------------

#[laravel::test(app = app::testing::create)]
async fn read_only_refuses_writes_and_nothing_persists(app: Application) {
    seed(&app).await;
    let before = book_titles(&app).await;

    // Reads work...
    let (code, report) = pry_json(&app, "await db.books.count()", &["--read-only"]).await;
    assert_eq!(code, 0);
    assert_eq!(report["result"], json!(3));
    assert_eq!(report["mode"], json!("read-only"));

    // Every kind of write is refused with exit code 3...
    for script in [
        r#"await db.books.where("title", "Dune").update({ title: "Changed" })"#,
        r#"await db.books.insert({ user_id: 1, title: "New" })"#,
        r#"await db.books.where("title", "Dune").delete()"#,
        r#"await db.execute("update books set title = 'Changed'")"#,
        r#"await db.query("delete from books returning *")"#,
        r#"await db.query("update books set title = 'Changed'")"#,
        r#"await cache.put("key", 1)"#,
        r#"await queue.dispatch("ReindexBook", { book_id: 1 })"#,
        r#"await artisan("books:stats")"#,
        r#"await reparseBook(1)"#,
    ] {
        let (code, report) = pry_json(&app, script, &["--read-only"]).await;
        assert_eq!(code, 3, "`{script}` should be refused: {report}");
        assert_eq!(report["error"]["name"], json!("ReadOnlyError"), "{script}");
    }

    // Even a script that catches the refusal and carries on leaves no trace...
    let (code, _) = pry_json(
        &app,
        r#"try { await db.books.where("title", "Dune").update({ title: "Sneaky" }) } catch (e) {} await db.books.count()"#,
        &["--read-only"],
    )
    .await;
    assert_eq!(code, 0);
    assert_eq!(book_titles(&app).await, before, "nothing persisted");
    assert_eq!(
        eval(&app, "await db.scalar('select count(*) from jobs')").await,
        json!(0)
    );

    // Read-only functions still work...
    let (code, report) = pry_json(&app, "await bookStats()", &["--read-only"]).await;
    assert_eq!(code, 0);
    assert_eq!(report["result"], json!({ "books": 3 }));
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn dry_run_shows_writes_then_rolls_them_back(app: Application) {
    seed(&app).await;
    let before = book_titles(&app).await;

    let (code, report) = pry_json(
        &app,
        r#"
        await db.books.where("title", "Dune").update({ title: "Dune (dry run)" });
        await db.books.insert({ user_id: (await db.users.first()).id, title: "Draft" });
        await queue.dispatch("ReindexBook", { book_id: 1 });
        [await db.books.count(), (await db.books.orderBy("id").first()).title]
        "#,
        &["--dry-run"],
    )
    .await;
    assert_eq!(code, 0, "{report}");
    assert_eq!(report["mode"], json!("dry-run"));
    assert_eq!(
        report["result"],
        json!([4, "Dune (dry run)"]),
        "the script sees its own writes"
    );

    assert_eq!(book_titles(&app).await, before, "the writes rolled back");
    assert_eq!(
        eval(&app, "await db.scalar('select count(*) from jobs')").await,
        json!(0),
        "the queued job was discarded"
    );

    // Side effects a transaction can't undo are refused...
    let (code, report) = pry_json(&app, r#"await cache.forget("key")"#, &["--dry-run"]).await;
    assert_eq!(code, 3);
    assert_eq!(report["error"]["name"], json!("DryRunError"));
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn read_only_sessions_roll_back_every_turn(app: Application) {
    seed(&app).await;
    let session = Session::start(
        &app,
        SessionOptions {
            mode: Mode::DryRun,
            ..SessionOptions::default()
        },
    )
    .await
    .unwrap();

    let deleted = session
        .eval(r#"await db.books.where("title", "Ulysses").delete()"#)
        .await;
    assert_eq!(deleted.result.unwrap(), Output::Value(json!(1)));
    let count = session.eval("await db.books.count()").await;
    assert_eq!(
        count.result.unwrap(),
        Output::Value(json!(3)),
        "the next turn starts from the rolled-back data"
    );

    // Toggling modes, as /ro does...
    session.set_mode(Mode::ReadOnly);
    let refused = session
        .eval(r#"await db.books.where("title", "Ulysses").delete()"#)
        .await;
    assert_eq!(refused.result.unwrap_err().name(), "ReadOnlyError");
    session.set_mode(Mode::Normal);
    let deleted = session
        .eval(r#"await db.books.where("title", "Ulysses").delete()"#)
        .await;
    assert_eq!(deleted.result.unwrap(), Output::Value(json!(1)));
    assert_eq!(
        session.eval("await db.books.count()").await.result.unwrap(),
        Output::Value(json!(2))
    );
    close_databases().await;
}

// -------------------------------------------------------------------------------------------------
// Timeouts
// -------------------------------------------------------------------------------------------------

#[laravel::test(app = app::testing::create)]
async fn timeout_cancels_busy_loops_and_slow_awaits(app: Application) {
    let started = std::time::Instant::now();
    let (code, report) = pry_json(&app, "while (true) {}", &["--timeout", "0.3"]).await;
    assert_eq!(code, 124);
    assert_eq!(report["error"]["name"], json!("TimeoutError"));

    let (code, report) = pry_json(&app, "await sleep(10000)", &["--timeout", "0.3"]).await;
    assert_eq!(code, 124);
    assert_eq!(report["error"]["name"], json!("TimeoutError"));
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "both runs were cut off"
    );

    // Fast scripts aren't affected...
    let (code, _) = pry_json(&app, "await sleep(10); 1", &["--timeout", "5"]).await;
    assert_eq!(code, 0);
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn a_timed_out_write_rolls_back(app: Application) {
    seed(&app).await;
    let before = book_titles(&app).await;
    let (code, _) = pry_json(
        &app,
        r#"await db.transaction(async () => { await db.books.where("title", "Dune").update({ title: "Half done" }); await sleep(10000) })"#,
        &["--timeout", "0.3"],
    )
    .await;
    assert_eq!(code, 124);
    assert_eq!(book_titles(&app).await, before);
    close_databases().await;
}

// -------------------------------------------------------------------------------------------------
// Persistent REPL sessions
// -------------------------------------------------------------------------------------------------

#[laravel::test(app = app::testing::create)]
async fn repl_sessions_keep_variables_across_turns(app: Application) {
    seed(&app).await;
    let session = Session::start(
        &app,
        SessionOptions {
            relax_declarations: true,
            origin: "repl".into(),
            ..SessionOptions::default()
        },
    )
    .await
    .unwrap();

    let value = |evaluation: prybox::Evaluation| evaluation.result.unwrap().to_json();

    assert_eq!(
        value(session.eval("let count = await db.books.count()").await),
        Json::Null
    );
    assert_eq!(value(session.eval("count * 2").await), json!(6));
    assert_eq!(
        value(
            session
                .eval("const dune = await db.books.where('title', 'Dune').first()")
                .await
        ),
        Json::Null
    );
    assert_eq!(value(session.eval("dune.pages").await), json!(412));
    assert_eq!(
        value(session.eval("function double(n) { return n * 2 }").await),
        Json::Null
    );
    assert_eq!(value(session.eval("double(dune.pages)").await), json!(824));
    assert_eq!(
        value(session.eval("class Shelf { constructor(b) { this.books = b } }").await),
        Json::Null
    );
    assert_eq!(
        value(session.eval("new Shelf([dune.title]).books").await),
        json!(["Dune"])
    );

    // Re-running an edited declaration from history works, as in a browser console...
    assert_eq!(value(session.eval("let count = 10").await), Json::Null);
    assert_eq!(value(session.eval("count").await), json!(10));
    assert_eq!(value(session.eval("const dune = 'redeclared'").await), Json::Null);
    assert_eq!(value(session.eval("dune").await), json!("redeclared"));

    // An error doesn't lose the session's state...
    assert!(session.eval("undefinedVariable.boom").await.result.is_err());
    assert_eq!(value(session.eval("count + 1").await), json!(11));
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn table_renders_rows(app: Application) {
    seed(&app).await;
    let session = Session::start(&app, SessionOptions::default()).await.unwrap();
    let output = session
        .eval("table(await db.books.select('title', 'pages').orderBy('id').get())")
        .await
        .result
        .unwrap();
    let Output::Table { rows, .. } = &output else {
        panic!("expected a table, got {output:?}")
    };
    assert_eq!(rows[0], json!({ "title": "Dune", "pages": 412 }));

    let rendered = prybox::output::render(&output, &prybox::output::RenderStyle::default()).unwrap();
    assert!(
        rendered.contains("Ulysses") && rendered.ends_with("(3 rows)"),
        "{rendered}"
    );
    close_databases().await;
}

// -------------------------------------------------------------------------------------------------
// Framework bindings
// -------------------------------------------------------------------------------------------------

#[laravel::test(app = app::testing::create)]
async fn one_script_queries_forgets_the_cache_and_dispatches_a_job(app: Application) {
    seed(&app).await;
    eval(&app, r#"await cache.put("books:count", 999, 600)"#).await;

    let report = eval(
        &app,
        r#"
        const before = await cache.get("books:count");
        const dune = await db.books.where("title", "Dune").first();
        const forgot = await cache.forget("books:count");
        const job = await queue.dispatch("ReindexBook", { book_id: dune.id });
        await queue.dispatchSync("reindex-book", { book_id: dune.id });
        ({
            before,
            forgot,
            after: await cache.get("books:count", "missing"),
            queued: job.job,
            jobs: await db.scalar("select count(*) from jobs"),
            reindexed: (await db.books.find(dune.id)).reindex_count,
        })
        "#,
    )
    .await;

    assert_eq!(
        report,
        json!({ "before": 999, "forgot": true, "after": "missing", "queued": "reindex-book", "jobs": 1, "reindexed": 1 })
    );
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn unknown_jobs_list_the_registered_ones(app: Application) {
    let (code, report) = pry_json(&app, r#"await queue.dispatch("Nope", {})"#, &[]).await;
    assert_eq!(code, 1);
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .contains("ReindexBook, RetitleBook"),
        "{report}"
    );
    let (code, report) = pry_json(&app, r#"await queue.dispatch("ReindexBook", { wrong: true })"#, &[]).await;
    assert_eq!(code, 1);
    assert!(
        report["error"]["message"].as_str().unwrap().contains("book_id"),
        "{report}"
    );
    let jobs = eval(&app, "(await queue.jobs()).map(j => j.type)").await;
    assert_eq!(
        jobs,
        json!(["ReindexBook", "RetitleBook"]),
        "found by prybox::jobs!(), with nothing registered by hand"
    );
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn raw_queries_and_transactions(app: Application) {
    seed(&app).await;

    let rows = eval(
        &app,
        r#"await db.query("select title, pages from books where pages > ? order by pages", [350])"#,
    )
    .await;
    assert_eq!(
        rows,
        json!([{ "title": "Dune", "pages": 412 }, { "title": "Ulysses", "pages": 730 }])
    );
    assert_eq!(
        eval(&app, r#"(await db.first("select title from books order by id")).title"#).await,
        json!("Dune")
    );
    let result = eval(
        &app,
        r#"await db.execute("update books set pages = pages + 1 where pages < ?", [500])"#,
    )
    .await;
    assert_eq!(result["rowsAffected"], json!(2));

    // A transaction that throws rolls back; one that returns commits...
    let (code, _) = pry_json(
        &app,
        r#"await db.transaction(async () => { await db.books.updateAll({ pages: 0 }); throw new Error("abort") })"#,
        &[],
    )
    .await;
    assert_eq!(code, 1);
    assert_eq!(eval(&app, "await db.books.where('pages', 0).count()").await, json!(0));
    assert_eq!(
        eval(
            &app,
            r#"await db.transaction(async () => db.books.where("title", "Emma").update({ pages: 1 }))"#
        )
        .await,
        json!(1)
    );
    assert_eq!(
        eval(&app, r#"await db.books.where("title", "Emma").value("pages")"#).await,
        json!(1)
    );

    // Nested transactions are savepoints...
    let nested = eval(
        &app,
        r#"
        await db.transaction(async () => {
            await db.books.where("title", "Emma").update({ pages: 2 });
            try {
                await db.transaction(async () => { await db.books.where("title", "Emma").update({ pages: 3 }); throw new Error("inner") });
            } catch (e) {}
        });
        await db.books.where("title", "Emma").value("pages")
        "#,
    )
    .await;
    assert_eq!(nested, json!(2));

    assert_eq!(eval(&app, "(await db.tables()).includes('books')").await, json!(true));
    assert_eq!(
        eval(&app, "(await db.columns('books')).map(c => c.name).includes('title')").await,
        json!(true)
    );
    let driver = eval(&app, "await db.driver()").await;
    assert!(
        ["SQLite", "PostgreSQL", "MySQL", "MariaDB"].contains(&driver.as_str().unwrap()),
        "{driver}"
    );
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn config_routes_artisan_crypt_and_hash(app: Application) {
    seed(&app).await;

    assert_eq!(eval(&app, r#"await config("app.env")"#).await, json!("testing"));
    assert_eq!(
        eval(&app, r#"await config("database.default")"#).await,
        eval(&app, "(await db.connections()).default").await
    );
    assert_eq!(
        eval(&app, r#"await config("demo.greeting")"#).await,
        json!("hello from the demo app")
    );
    assert!(eval(&app, "await config()").await["app"]["name"].is_string());
    assert_eq!(
        eval(&app, r#"await config("app.key")"#).await,
        json!("[redacted]"),
        "secrets aren't exposed"
    );

    assert!(eval(&app, "Array.isArray(await routes())").await.as_bool().unwrap());

    let result = eval(&app, r#"await artisan("books:stats")"#).await;
    assert_eq!(
        result,
        json!({ "exitCode": 0, "output": "books: 3\n", "errorOutput": "" })
    );
    let (code, _) = pry_json(&app, r#"await artisan("pry -e 1")"#, &[]).await;
    assert_eq!(code, 1, "prybox can't run itself");

    assert_eq!(
        eval(&app, r#"await crypt.decrypt(await crypt.encrypt({ secret: [1, 2] }))"#).await,
        json!({ "secret": [1, 2] })
    );
    assert_eq!(
        eval(&app, r#"await crypt.decryptString(await crypt.encryptString("token"))"#).await,
        json!("token")
    );
    assert_eq!(
        eval(
            &app,
            r#"const h = await hash.make("secret"); [await hash.check("secret", h), await hash.check("wrong", h)]"#
        )
        .await,
        json!([true, false])
    );
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn custom_functions_receive_the_app_and_arguments(app: Application) {
    seed(&app).await;
    let id = eval(&app, r#"(await db.books.where("title", "Emma").first()).id"#).await;
    assert_eq!(
        eval(&app, &format!("await reparseBook({id})")).await,
        json!({ "reparsed": id })
    );
    assert_eq!(
        eval(
            &app,
            &format!("await fns.reparseBook({id}); (await db.books.find({id})).pages")
        )
        .await,
        json!(302)
    );
    assert_eq!(eval(&app, "await bookStats()").await, json!({ "books": 3 }));
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn storage_reads_and_writes(app: Application) {
    let result = eval(
        &app,
        r#"
        await storage.put("prybox-test/hello.txt", "hi there");
        const read = await storage.get("prybox-test/hello.txt");
        const existed = await storage.exists("prybox-test/hello.txt");
        await storage.delete("prybox-test/hello.txt");
        [read, existed, await storage.exists("prybox-test/hello.txt")]
        "#,
    )
    .await;
    assert_eq!(result, json!(["hi there", true, false]));
    close_databases().await;
}

// -------------------------------------------------------------------------------------------------
// Configuration
// -------------------------------------------------------------------------------------------------

#[laravel::test]
async fn the_command_name_is_configurable() {
    let app = app::testing::configure()
        .with_providers(|providers| {
            providers.add(app::prybox().command_name("tinker").build());
        })
        .create();

    let result = app.command("tinker -e '6 * 7'").await;
    result.assert_successful().assert_output_contains("42");
}

#[laravel::test]
async fn the_audit_hook_sees_every_evaluation() {
    let events: Arc<Mutex<Vec<AuditEvent>>> = Arc::default();
    let recorded = Arc::clone(&events);
    let app = app::testing::configure()
        .with_providers(move |providers| {
            providers.add(
                app::prybox()
                    .on_audit(move |event| recorded.lock().unwrap().push(event.clone()))
                    .build(),
            );
        })
        .create();

    let (code, _) = pry_json(&app, "await db.books.count()", &["--read-only"]).await;
    assert_eq!(code, 0);
    let (code, _) = pry_json(&app, "throw new Error('audited')", &[]).await;
    assert_eq!(code, 1);

    let events = events.lock().unwrap();
    let phases: Vec<AuditPhase> = events.iter().map(|event| event.phase).collect();
    assert_eq!(
        phases,
        [
            AuditPhase::Started,
            AuditPhase::Finished,
            AuditPhase::Started,
            AuditPhase::Finished
        ]
    );
    assert_eq!(events[0].source, "await db.books.count()");
    assert_eq!(events[0].mode, Mode::ReadOnly);
    assert_eq!(events[0].origin, "execute");
    assert!(events[1].duration.is_some() && events[1].error.is_none());
    assert!(events[3].error.as_deref().unwrap().contains("audited"));
}

#[laravel::test]
async fn sessions_can_default_to_read_only() {
    let app = app::testing::configure()
        .with_providers(|providers| {
            providers.add(app::prybox().default_mode(Mode::ReadOnly).build());
        })
        .create();

    let (code, report) = pry_json(&app, "await db.books.insert({ user_id: 1, title: 'x' })", &[]).await;
    assert_eq!(code, 3, "sessions start read-only: {report}");
    assert_eq!(report["mode"], json!("read-only"));

    let (code, report) = pry_json(&app, "1", &["--write"]).await;
    assert_eq!(code, 0);
    assert_eq!(report["mode"], json!("normal"), "--write opts in");
}

#[laravel::test(app = app::testing::create)]
async fn flags_conflict_sensibly(app: Application) {
    let (code, _, stderr) = pry(&app, &["-e", "1", "--read-only", "--dry-run"]).await;
    assert_ne!(code, 0);
    assert!(stderr.contains("can't be used with"), "{stderr}");
    close_databases().await;
}

// -------------------------------------------------------------------------------------------------
// PsySH-style conveniences: `_`, `_e`, timeit, variables, included files
// -------------------------------------------------------------------------------------------------

#[laravel::test(app = app::testing::create)]
async fn underscore_holds_the_last_result_and_error(app: Application) {
    seed(&app).await;
    let session = Session::start(
        &app,
        SessionOptions {
            relax_declarations: true,
            ..SessionOptions::default()
        },
    )
    .await
    .unwrap();
    let value = |evaluation: prybox::Evaluation| evaluation.result.unwrap().to_json();

    value(session.eval("await db.books.count()").await);
    assert_eq!(value(session.eval("_ * 10").await), json!(30), "`_` is the last result");
    assert_eq!(
        value(session.eval("_ + 1").await),
        json!(31),
        "...and follows each result"
    );

    assert!(session.eval("null.boom").await.result.is_err());
    let (name, _, stack) = session.last_error().await.unwrap();
    assert_eq!(name, "TypeError");
    assert!(
        stack.contains("<input>"),
        "/wtf's full stack includes the input's frames: {stack}"
    );
    assert_eq!(
        value(session.eval("_e.name").await),
        json!("TypeError"),
        "`_e` is the last error"
    );

    // Framework errors count too...
    assert!(
        session
            .eval("await db.books.where('titel', 1).get()")
            .await
            .result
            .is_err()
    );
    assert!(
        value(session.eval("_e.message").await)
            .as_str()
            .unwrap()
            .contains("did you mean")
    );
    let (_, message, _) = session.last_error().await.unwrap();
    assert!(message.contains("titel"));

    // Assigning `_` yourself makes it an ordinary variable...
    value(session.eval("_ = 'mine'").await);
    value(session.eval("1 + 1").await);
    assert_eq!(value(session.eval("_").await), json!("mine"));
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn timeit_measures_functions(app: Application) {
    seed(&app).await;
    let report = eval(&app, "await timeit(() => db.books.count(), 5)").await;
    assert_eq!(report["runs"], json!(5));
    assert_eq!(report["result"], json!(3));
    assert!(report["avgMs"].as_f64().unwrap() >= 0.0);
    assert!(report["minMs"].as_f64().unwrap() <= report["maxMs"].as_f64().unwrap());

    let slow = eval(&app, "(await timeit(() => sleep(20))).avgMs").await;
    assert!(slow.as_f64().unwrap() >= 19.0, "{slow}");
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn user_variables_leave_out_prybox_globals(app: Application) {
    let session = Session::start(
        &app,
        SessionOptions {
            relax_declarations: true,
            ..SessionOptions::default()
        },
    )
    .await
    .unwrap();
    assert!(
        session.user_variables().await.is_empty(),
        "nothing before the script defines anything"
    );

    session
        .eval("let count = 3; const shelf = ['Dune']; function double(n) { return n * 2 }")
        .await
        .result
        .unwrap();
    let names: Vec<(String, String)> = session
        .user_variables()
        .await
        .into_iter()
        .map(|(name, kind, _)| (name, kind))
        .collect();
    assert_eq!(
        names,
        [
            ("count".into(), "number".into()),
            ("shelf".into(), "array(1)".into()),
            ("double".into(), "function".into())
        ]
    );
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn included_files_run_first(app: Application) {
    seed(&app).await;
    let helpers = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/helpers.js");
    let (code, report) = pry_json(&app, "[greeting, await bookTitles()]", &["-i", helpers]).await;
    assert_eq!(code, 0, "{report}");
    assert_eq!(report["result"], json!(["hello", ["Dune", "Emma", "Ulysses"]]));

    let broken = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/broken.js");
    let (code, report) = pry_json(&app, "'never runs'", &["--include", broken]).await;
    assert_eq!(code, 1);
    assert!(
        report["error"]["message"].as_str().unwrap().contains("broken.js"),
        "{report}"
    );
    close_databases().await;
}

// -------------------------------------------------------------------------------------------------
// Real models: `prybox::models!()` in src/models/mod.rs
// -------------------------------------------------------------------------------------------------

#[laravel::test(app = app::testing::create)]
async fn model_creates_hash_passwords_and_hide_them(app: Application) {
    let created = eval(
        &app,
        r#"await User.create({ name: "Ann", email: "ann@example.com", password: "s3cret" })"#,
    )
    .await;
    assert_eq!(created["name"], json!("Ann"));
    assert!(
        created.get("password").is_none(),
        "the model never shows its PasswordHash: {created}"
    );

    let stored = eval(
        &app,
        r#"await db.scalar("select password from users where email = ?", ["ann@example.com"])"#,
    )
    .await;
    let stored = stored.as_str().unwrap();
    assert_ne!(stored, "s3cret", "the password is hashed, not stored as typed");
    assert_eq!(
        eval(&app, &format!("await hash.check('s3cret', {stored:?})")).await,
        json!(true)
    );

    // Changing it through a record hashes it too...
    eval(
        &app,
        r#"const ann = await User.where("email", "ann@example.com").first(); await ann.update({ password: "n3w" })"#,
    )
    .await;
    let changed = eval(
        &app,
        r#"await db.scalar("select password from users where email = ?", ["ann@example.com"])"#,
    )
    .await;
    assert_eq!(
        eval(&app, &format!("await hash.check('n3w', {changed})")).await,
        json!(true)
    );

    // ...and the table proxy refuses to write it as plain text...
    let (code, report) = pry_json(
        &app,
        r#"await db.users.where("email", "ann@example.com").update({ password: "plain" })"#,
        &[],
    )
    .await;
    assert_eq!(code, 1);
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .contains("secret column of the `User` model"),
        "{report}"
    );
    let (code, _) = pry_json(
        &app,
        r#"await db.users.insert({ name: "x", email: "x@x.io", password: "plain" })"#,
        &[],
    )
    .await;
    assert_eq!(code, 1);
    let (code, _) = pry_json(&app, r#"await User.pluck("password")"#, &[]).await;
    assert_eq!(code, 1, "a model query won't show a secret column");
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn model_writes_run_hooks(app: Application) {
    seed(&app).await;
    let book = eval(
        &app,
        r#"await Book.create({ user_id: (await User.first()).id, title: "   Spaced Out   " })"#,
    )
    .await;
    assert_eq!(
        book["title"],
        json!("Spaced Out"),
        "the creating hook trimmed the title"
    );
    assert_eq!(book["pages"], json!(0), "with the database's default");

    // The deleting hook refuses a locked book; the table proxy would skip the hook...
    eval(
        &app,
        r#"await Book.create({ user_id: (await User.first()).id, title: "LOCKED" })"#,
    )
    .await;
    let (code, report) = pry_json(&app, r#"await Book.where("title", "LOCKED").delete()"#, &[]).await;
    assert_eq!(code, 1, "{report}");
    assert_eq!(
        eval(&app, r#"await Book.where("title", "LOCKED").count()"#).await,
        json!(1)
    );
    assert_eq!(
        eval(&app, r#"await Book.where("title", "Spaced Out").delete()"#).await,
        json!(1)
    );
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn model_queries_load_relations(app: Application) {
    seed(&app).await;
    let book = eval(&app, r#"await Book.where("title", "Ulysses").with("user").first()"#).await;
    assert_eq!(book["user"]["name"], json!("Mia"));

    let sam = eval(&app, r#"await User.with("books").where("name", "Sam").first()"#).await;
    let titles: Vec<&str> = sam["books"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["title"].as_str().unwrap())
        .collect();
    assert_eq!(titles.len(), 2);
    assert!(titles.contains(&"Dune") && titles.contains(&"Emma"));

    let loaded = eval(
        &app,
        r#"const u = await User.where("name", "Mia").first(); await u.load("books"); u.books.map(b => b.title)"#,
    )
    .await;
    assert_eq!(loaded, json!(["Ulysses"]));

    let (code, report) = pry_json(&app, r#"await User.with("nope").get()"#, &[]).await;
    assert_eq!(code, 1);
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Its relations: books"),
        "{report}"
    );
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn model_queries_filter_count_and_update(app: Application) {
    seed(&app).await;
    assert_eq!(eval(&app, "await Book.count()").await, json!(3));
    assert_eq!(
        eval(
            &app,
            r#"await Book.where("pages", ">", 350).orderBy("pages", "desc").get().then(bs => bs.map(b => b.title))"#
        )
        .await,
        json!(["Ulysses", "Dune"])
    );
    assert_eq!(
        eval(&app, r#"(await Book.find((await Book.first()).id)).title"#).await,
        json!("Dune")
    );
    assert_eq!(
        eval(&app, r#"await Book.where("title", "Nope").first()"#).await,
        Json::Null
    );
    assert_eq!(
        eval(&app, r#"await Book.where("pages", "<", 500).update({ pages: 1 })"#).await,
        json!(2)
    );
    assert_eq!(eval(&app, r#"await Book.where("pages", 1).count()"#).await, json!(2));
    let record = eval(
        &app,
        r#"const b = await Book.where("title", "Emma").first(); await b.update({ title: "Emma (2nd ed.)" }); b.title"#,
    )
    .await;
    assert_eq!(record, json!("Emma (2nd ed.)"));

    let (code, report) = pry_json(&app, r#"await Book.update({ pages: 0 })"#, &[]).await;
    assert_eq!(code, 1);
    assert!(report["error"]["message"].as_str().unwrap().contains("updateAll"));
    let (code, report) = pry_json(&app, r#"await Book.select("title").get()"#, &[]).await;
    assert_eq!(code, 1);
    assert!(
        report["error"]["message"].as_str().unwrap().contains("whole models"),
        "{report}"
    );
    let (code, report) = pry_json(&app, r#"await Book.create({ user_id: 1, title: 5 })"#, &[]).await;
    assert_eq!(code, 1);
    assert!(
        report["error"]["message"].as_str().unwrap().contains("Book.title"),
        "{report}"
    );
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn model_writes_follow_read_only_and_dry_run(app: Application) {
    seed(&app).await;
    let (code, report) = pry_json(
        &app,
        r#"await User.create({ name: "X", email: "x@x.io", password: "p" })"#,
        &["--read-only"],
    )
    .await;
    assert_eq!(code, 3, "{report}");
    let (code, report) = pry_json(
        &app,
        r#"await (await Book.first()).update({ title: "Nope" })"#,
        &["--read-only"],
    )
    .await;
    assert_eq!(code, 3, "{report}");

    let (code, report) = pry_json(
        &app,
        r#"await Book.where("title", "Dune").update({ title: "Dune (dry)" }); (await Book.where("title", "Dune (dry)").first()).title"#,
        &["--dry-run"],
    )
    .await;
    assert_eq!(code, 0, "{report}");
    assert_eq!(report["result"], json!("Dune (dry)"));
    assert_eq!(
        eval(&app, r#"await Book.where("title", "Dune").count()"#).await,
        json!(1),
        "rolled back"
    );
    close_databases().await;
}

// -------------------------------------------------------------------------------------------------
// #[prybox::expose]
// -------------------------------------------------------------------------------------------------

#[laravel::test(app = app::testing::create)]
async fn exposed_functions_take_typed_arguments(app: Application) {
    seed(&app).await;
    let id = eval(&app, r#"(await Book.where("title", "Dune").first()).id"#).await;
    assert_eq!(
        eval(&app, &format!("await bookSummary({id}, true)")).await,
        json!({ "title": "Dune", "pages": 412, "author": "Sam" })
    );
    assert_eq!(
        eval(&app, &format!("(await bookSummary({id})).author")).await,
        Json::Null,
        "Option parameters may be left out"
    );
    assert_eq!(
        eval(&app, r#"shout("quiet")"#).await,
        json!("QUIET"),
        "plain functions work, under their own name"
    );
    assert_eq!(
        eval(&app, &format!("await reparseBook({id})")).await,
        json!({ "reparsed": id })
    );

    let (code, report) = pry_json(&app, r#"await bookSummary("x")"#, &[]).await;
    assert_eq!(code, 1);
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .contains("argument 1 (`id`)"),
        "{report}"
    );
    let (code, _) = pry_json(&app, "await bookSummary(999999)", &[]).await;
    assert_eq!(code, 1, "the function's own error comes through");
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn exposed_functions_respect_read_only(app: Application) {
    seed(&app).await;
    let id = eval(&app, r#"(await Book.first()).id"#).await;
    let (code, _) = pry_json(&app, &format!("await reparseBook({id})"), &["--read-only"]).await;
    assert_eq!(code, 3, "an exposed function is a write unless marked read_only");
    let (code, report) = pry_json(&app, &format!("(await bookSummary({id})).title"), &["--read-only"]).await;
    assert_eq!(code, 0, "{report}");
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn exposed_services_resolve_from_the_container(app: Application) {
    seed(&app).await;
    let id = eval(&app, r#"(await Book.where("title", "Dune").first()).id"#).await;
    assert_eq!(eval(&app, &format!("await Library.lend({id})")).await, json!("Dune"));
    eval(&app, &format!("await fns.Library.lend({id})")).await;
    assert_eq!(
        eval(&app, "await Library.loans()").await,
        json!(2),
        "the container's singleton, shared across calls"
    );
    assert_eq!(
        eval(&app, r#"await Library.branch(" HQ")"#).await,
        json!("prybox demo HQ"),
        "&Application is injected"
    );
    assert_eq!(
        eval(&app, "await Library.limit()").await,
        json!(5),
        "a marked associated function"
    );
    assert_eq!(
        eval(&app, "Object.keys(Library)").await,
        json!(["branch", "lend", "limit", "loans"]),
        "skip and private methods stay out"
    );

    let (code, report) = pry_json(&app, r#"await Library.lend("x")"#, &[]).await;
    assert_eq!(code, 1);
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Library.lend(): argument 1 (`book_id`)"),
        "{report}"
    );
    let (code, _) = pry_json(&app, "await Library.lend(999999)", &[]).await;
    assert_eq!(code, 1, "the method's own error comes through");

    let (code, _) = pry_json(&app, &format!("await Library.lend({id})"), &["--read-only"]).await;
    assert_eq!(code, 3, "a method is a write unless marked read_only");
    let (code, report) = pry_json(&app, "await Library.loans()", &["--read-only"]).await;
    assert_eq!(code, 0, "{report}");

    let session = Session::start(&app, SessionOptions::default()).await.unwrap();
    let lend = session.functions().iter().find(|f| f.name == "Library.lend").unwrap();
    assert_eq!(lend.params, [("book_id".to_owned(), "i64".to_owned())]);
    assert!(!lend.read_only && lend.doc.contains("Lend a book"));
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn services_macro_finds_container_services(app: Application) {
    seed(&app).await;
    assert_eq!(
        eval(&app, "Object.keys(Catalog)").await,
        json!([
            "check",
            "loanCount",
            "localCount",
            "matching",
            "options",
            "preview",
            "rank",
            "sameAuthor",
            "search",
            "searches",
            "tally"
        ]),
        "pub &self methods scripts can call; not &mut self, pub(crate), skip, or parameters serde can't read \
         (`rank` takes the catalog's own `Value`, which only looks like one; `raw` is unsafe)"
    );
    assert_eq!(
        eval(&app, r#"await Catalog.search("u")"#).await,
        json!(["Dune", "Ulysses"])
    );
    assert_eq!(eval(&app, r#"await Catalog.search("u", 1)"#).await, json!(["Dune"]));
    assert_eq!(
        eval(&app, "await Catalog.searches()").await,
        json!(2),
        "the container's singleton"
    );
    eval(&app, "await Library.lend((await Book.first()).id)").await;
    assert_eq!(
        eval(&app, "await Catalog.loanCount()").await,
        json!(1),
        "Inject<T> parameters resolve, with their type inferred"
    );

    let (code, report) = pry_json(&app, r#"await Catalog.check("")"#, &[]).await;
    assert_eq!(code, 1);
    assert_eq!(
        report["error"]["message"],
        json!("a title is required"),
        "an error that only displays"
    );
    let (code, report) = pry_json(&app, "await Catalog.options()", &[]).await;
    assert_eq!(code, 1);
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .contains("doesn't implement `Serialize`"),
        "{report}"
    );

    assert_eq!(
        eval(&app, "Object.keys(Pricing)").await,
        json!(["currency", "quote"]),
        "a factory function's service"
    );
    assert_eq!(eval(&app, "await Pricing.quote(412)").await, json!(20.6));
    assert_eq!(
        eval(&app, "await Pricing.currency()").await,
        json!("EUR"),
        "a marked associated function"
    );
    assert_eq!(
        eval(&app, "Object.keys(Library)").await,
        json!(["branch", "lend", "limit", "loans"]),
        "an annotated impl wins"
    );

    let (code, _) = pry_json(&app, r#"await Catalog.search("u")"#, &["--read-only"]).await;
    assert_eq!(code, 3, "discovered methods are writes");
    let (code, report) = pry_json(&app, "await Catalog.searches()", &["--read-only"]).await;
    assert_eq!(code, 0, "unless marked read_only: {report}");

    let session = Session::start(&app, SessionOptions::default()).await.unwrap();
    let search = session.functions().iter().find(|f| f.name == "Catalog.search").unwrap();
    assert_eq!(
        search.params,
        [
            ("term".to_owned(), "String".to_owned()),
            ("limit".to_owned(), "Option<u64>".to_owned())
        ]
    );
    assert!(search.doc.contains("Titles containing"));
    close_databases().await;
}

#[laravel::test]
async fn with_fn_overrides_an_exposed_function() {
    let app = app::testing::configure()
        .with_providers(|providers| {
            providers.add(
                app::prybox()
                    .with_read_fn("shout", |_app, _args| async move { Ok(json!("overridden")) })
                    .build(),
            );
        })
        .create();
    let (code, report) = pry_json(&app, r#"shout("x")"#, &[]).await;
    assert_eq!(code, 0, "{report}");
    assert_eq!(report["result"], json!("overridden"));
}

#[laravel::test(app = app::testing::create)]
async fn sessions_list_functions_and_models(app: Application) {
    let session = Session::start(&app, SessionOptions::default()).await.unwrap();
    let functions: Vec<(String, &str)> = session.functions().iter().map(|f| (f.name.clone(), f.source)).collect();
    assert!(functions.contains(&("bookSummary".into(), "expose")));
    assert!(functions.contains(&("bookStats".into(), "with_fn")));
    let summary = session.functions().iter().find(|f| f.name == "bookSummary").unwrap();
    assert_eq!(
        summary.params,
        [
            ("id".to_owned(), "i64".to_owned()),
            ("with_author".to_owned(), "Option<bool>".to_owned())
        ]
    );
    assert!(summary.read_only && summary.doc.contains("Summarize"));

    let models: Vec<String> = session.models().into_iter().map(|(name, _, _)| name).collect();
    assert_eq!(models, ["Book", "Event", "User"]);
    close_databases().await;
}

// -------------------------------------------------------------------------------------------------
// Panics in app code
// -------------------------------------------------------------------------------------------------

#[laravel::test(app = app::testing::create)]
async fn a_panic_in_app_code_is_a_catchable_error(app: Application) {
    let (code, stdout, stderr) = pry(&app, &["-e", "crash(3)", "--json"]).await;
    assert_eq!(code, 1);
    let report: Json =
        serde_json::from_str(stdout.trim()).unwrap_or_else(|_| panic!("stdout is exactly one JSON object: {stdout:?}"));
    assert!(
        !stderr.contains("panicked at"),
        "the panic doesn't print over the output: {stderr:?}"
    );
    assert_eq!(report["error"]["name"], json!("PanicError"));
    let message = report["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("index out of bounds") && message.contains("services/mod.rs"),
        "{message}"
    );

    assert_eq!(
        eval(
            &app,
            "let caught; try { await crash(3) } catch (e) { caught = e.name } caught"
        )
        .await,
        json!("PanicError")
    );
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn a_panic_doesnt_end_the_session(app: Application) {
    let session = Session::start(
        &app,
        SessionOptions {
            relax_declarations: true,
            ..SessionOptions::default()
        },
    )
    .await
    .unwrap();
    session.eval("let kept = 42").await.result.unwrap();
    assert_eq!(
        session.eval("await crash(1)").await.result.unwrap_err().name(),
        "PanicError"
    );
    assert_eq!(
        session.eval("kept").await.result.unwrap(),
        Output::Value(json!(42)),
        "variables survive the panic"
    );
    close_databases().await;
}

#[laravel::test]
async fn the_audit_log_records_each_evaluation() {
    let file = std::env::temp_dir().join(format!("prybox-audit-test-{}.log", std::process::id()));
    let _ = std::fs::remove_file(&file);
    let log = file.clone();
    let app = app::testing::configure()
        .with_providers(move |providers| {
            providers.add(app::prybox().audit_log(prybox::AuditLog::File(log)).build());
        })
        .create();

    pry_json(&app, "await db.books.count()", &["--read-only"]).await;
    pry_json(&app, "throw new Error('audited')", &[]).await;

    let lines: Vec<Json> = std::fs::read_to_string(&file)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let _ = std::fs::remove_file(&file);
    assert_eq!(
        lines.len(),
        4,
        "a started and a finished line per evaluation: {lines:?}"
    );
    assert_eq!(lines[0]["phase"], json!("started"));
    assert_eq!(lines[0]["source"], json!("await db.books.count()"));
    assert_eq!(lines[1]["mode"], json!("read-only"));
    assert!(lines[1]["duration_ms"].is_u64());
    assert_eq!(lines[1]["environment"], json!("testing"));
    assert!(lines[3]["error"].as_str().unwrap().contains("audited"));
}

// -------------------------------------------------------------------------------------------------
// Factories, found next to each model by `prybox::models!()`
// -------------------------------------------------------------------------------------------------

#[laravel::test(app = app::testing::create)]
async fn factories_create_through_the_model(app: Application) {
    let admin = eval(&app, r#"await User.factory().admin().create({ name: "Root" })"#).await;
    assert_eq!(admin["name"], json!("Root"), "overrides win over the definition");
    assert_eq!(admin["is_admin"], json!(true), "states apply");
    assert!(
        admin["email"].as_str().unwrap().contains('@'),
        "the definition fills the rest"
    );
    assert!(admin.get("password").is_none());
    let stored = eval(
        &app,
        r#"await db.scalar("select password from users where name = 'Root'")"#,
    )
    .await;
    assert_eq!(
        eval(&app, &format!("await hash.check('password', {stored})")).await,
        json!(true),
        "hashed by the model"
    );

    let books = eval(
        &app,
        r#"(await Book.factory().long().published().count(3).create()).map(b => ({ long: b.pages >= 800, published: b.published_at !== null, author: b.user_id }))"#,
    )
    .await;
    let books = books.as_array().unwrap();
    assert_eq!(books.len(), 3);
    assert!(
        books
            .iter()
            .all(|b| b["long"] == json!(true) && b["published"] == json!(true))
    );
    assert_eq!(
        eval(&app, "await User.count()").await,
        json!(4),
        "each book's definition created its own author"
    );

    let trimmed = eval(&app, r#"(await Book.factory().create({ title: "  Spaces  " })).title"#).await;
    assert_eq!(
        trimmed,
        json!("Spaces"),
        "the model's creating hook runs for factory rows too"
    );
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn factory_mistakes_create_nothing(app: Application) {
    let (code, report) = pry_json(&app, r#"await User.factory().state("nope").create()"#, &[]).await;
    assert_eq!(code, 1);
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Its states: admin"),
        "{report}"
    );

    let (code, report) = pry_json(&app, r#"await Book.factory().count(5).create({ pages: "lots" })"#, &[]).await;
    assert_eq!(code, 1);
    assert!(
        report["error"]["message"].as_str().unwrap().contains("Book.pages"),
        "{report}"
    );
    assert_eq!(
        eval(&app, "await Book.count()").await,
        json!(0),
        "a bad override is caught before any row is created"
    );

    assert_eq!(
        eval(&app, "(await prybox.models()).find(m => m.name === 'User').factory").await,
        json!(["admin"])
    );
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn factories_follow_read_only_and_dry_run(app: Application) {
    let (code, _) = pry_json(&app, "await User.factory().count(2).create()", &["--read-only"]).await;
    assert_eq!(code, 3);
    let (code, report) = pry_json(&app, "(await User.factory().count(2).create()).length", &["--dry-run"]).await;
    assert_eq!(code, 0, "{report}");
    assert_eq!(report["result"], json!(2));
    assert_eq!(eval(&app, "await User.count()").await, json!(0), "rolled back");
    close_databases().await;
}

// -------------------------------------------------------------------------------------------------
// Jobs, found by `prybox::jobs!()` and built from their stored form
// -------------------------------------------------------------------------------------------------

#[laravel::test(app = app::testing::create)]
async fn jobs_take_model_fields_as_keys(app: Application) {
    seed(&app).await;
    let id = eval(&app, r#"(await Book.where("title", "Dune").first()).id"#).await;
    eval(
        &app,
        &format!(r#"await queue.dispatchSync("RetitleBook", {{ book: {id}, title: "Dune Messiah" }})"#),
    )
    .await;
    assert_eq!(
        eval(&app, &format!("(await Book.find({id})).title")).await,
        json!("Dune Messiah"),
        "the job loaded the book by its key"
    );

    let (code, report) = pry_json(
        &app,
        r#"await queue.dispatchSync("RetitleBook", { book: 999999, title: "x" })"#,
        &[],
    )
    .await;
    assert_eq!(code, 1);
    let message = report["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("`RetitleBook`") && message.contains("999999"),
        "{message}"
    );

    let queued = eval(
        &app,
        &format!(r#"await queue.dispatch("RetitleBook", {{ book: {id}, title: "Later" }}, {{ queue: "low" }})"#),
    )
    .await;
    assert_eq!(queued["queue"], json!("low"));
    assert_eq!(
        eval(&app, "await db.scalar('select count(*) from jobs')").await,
        json!(1)
    );
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn discovered_jobs_follow_read_only_and_dry_run(app: Application) {
    seed(&app).await;
    let (code, _) = pry_json(
        &app,
        r#"await queue.dispatch("RetitleBook", { book: 1, title: "x" })"#,
        &["--read-only"],
    )
    .await;
    assert_eq!(code, 3);
    let (code, report) = pry_json(
        &app,
        r#"await queue.dispatch("ReindexBook", { book_id: 1 })"#,
        &["--dry-run"],
    )
    .await;
    assert_eq!(code, 0, "{report}");
    assert_eq!(
        eval(&app, "await db.scalar('select count(*) from jobs')").await,
        json!(0),
        "the dry run discarded the queued job"
    );
    close_databases().await;
}

// -------------------------------------------------------------------------------------------------
// Query features: or, groups, relationship existence, and model scopes
// -------------------------------------------------------------------------------------------------

#[laravel::test(app = app::testing::create)]
async fn or_where_binds_looser_than_and(app: Application) {
    seed(&app).await;
    // pages > 400 and title = "Dune"  OR  title = "Emma"
    let titles =
        r#".where("pages", ">", 400).where("title", "Dune").orWhere("title", "Emma").orderBy("id").pluck("title")"#;
    assert_eq!(
        eval(&app, &format!("await db.books{titles}")).await,
        json!(["Dune", "Emma"])
    );
    assert_eq!(
        eval(&app, &format!("await Book{titles}")).await,
        json!(["Dune", "Emma"])
    );

    let grouped = r#"await db.books.where("pages", ">", 350).where(q => q.where("title", "Dune").orWhere("title", "Emma")).pluck("title")"#;
    assert_eq!(
        eval(&app, grouped).await,
        json!(["Dune"]),
        "the group keeps its or inside the parentheses"
    );

    let mixed = r#"await db.books.whereIn("title", []).orWhereNull("isbn").orWhereBetween("pages", [700, 800]).orderBy("id").pluck("title")"#;
    assert_eq!(
        eval(&app, mixed).await,
        json!(["Emma", "Ulysses"]),
        "an empty whereIn matches nothing, even beside an or"
    );
    assert_eq!(
        eval(&app, r#"await db.books.whereNotIn("title", []).count()"#).await,
        json!(3)
    );
    assert_eq!(
        eval(&app, r#"await db.books.where(q => q).where("title", "Dune").count()"#).await,
        json!(1),
        "an empty group adds nothing"
    );
    assert_eq!(
        eval(&app, r#"await Book.where(q => q).orWhere("title", "Dune").count()"#).await,
        json!(1)
    );
    let sql = eval(&app, r#"(await db.books.whereIn("id", []).toSql()).sql"#).await;
    assert!(
        sql.as_str().unwrap().contains("0 = 1"),
        "laravel's own empty-list SQL: {sql}"
    );
    assert_eq!(
        eval(
            &app,
            r#"await db.books.where("title", "Dune").orWhere({ title: "Emma", pages: 1 }).count()"#
        )
        .await,
        json!(1)
    );

    let shown = eval(
        &app,
        r#"String(db.books.where("pages", ">", 1).orWhere(q => q.whereNull("isbn")))"#,
    )
    .await;
    assert!(
        shown.as_str().unwrap().contains("pages > 1 or (isbn is null)"),
        "{shown}"
    );
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn where_has_filters_by_related_rows(app: Application) {
    seed(&app).await;
    eval(
        &app,
        r#"await User.create({ name: "Reader", email: "reader@example.com", password: "secret" })"#,
    )
    .await;

    assert_eq!(
        eval(&app, r#"await User.has("books").orderBy("id").pluck("name")"#).await,
        json!(["Sam", "Mia"])
    );
    assert_eq!(
        eval(&app, r#"await User.doesntHave("books").pluck("name")"#).await,
        json!(["Reader"])
    );
    let long = r#"await User.whereHas("books", q => q.where("pages", ">", 700)).pluck("name")"#;
    assert_eq!(eval(&app, long).await, json!(["Mia"]));
    let short = r#"await User.whereDoesntHave("books", q => q.where("pages", "<", 350)).orderBy("id").pluck("name")"#;
    assert_eq!(eval(&app, short).await, json!(["Mia", "Reader"]));
    let either = r#"await User.where("name", "Reader").orWhereHas("books", q => q.where("title", "Dune")).orderBy("id").pluck("name")"#;
    assert_eq!(eval(&app, either).await, json!(["Sam", "Reader"]));

    // Nested: books whose author has a book over 700 pages.
    let nested =
        r#"await Book.whereHas("user", q => q.whereHas("books", b => b.where("pages", ">", 700))).pluck("title")"#;
    assert_eq!(eval(&app, nested).await, json!(["Ulysses"]));
    assert_eq!(
        eval(
            &app,
            r#"await Book.whereHas("user", q => q.where("is_admin", true)).count()"#
        )
        .await,
        json!(1)
    );

    let (code, report) = pry_json(&app, r#"await User.whereHas("posts").count()"#, &[]).await;
    assert_eq!(code, 1);
    assert!(
        report["error"]["message"].as_str().unwrap().contains("books"),
        "lists the relations: {report}"
    );
    let (code, report) = pry_json(
        &app,
        r#"await User.whereHas("books", q => q.where("nope", 1)).count()"#,
        &[],
    )
    .await;
    assert_eq!(code, 1);
    assert!(
        report["error"]["message"].as_str().unwrap().contains("nope"),
        "{report}"
    );
    let (code, _) = pry_json(&app, r#"await db.users.whereHas("books").count()"#, &[]).await;
    assert_eq!(code, 1, "table proxies have no relations");
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn model_scopes_are_query_methods(app: Application) {
    seed(&app).await;
    assert_eq!(eval(&app, "await Book.long().pluck('title')").await, json!(["Ulysses"]));
    assert_eq!(
        eval(&app, "await Book.newest().pluck('title')").await,
        json!(["Ulysses", "Emma", "Dune"])
    );
    assert_eq!(
        eval(&app, "await Book.newest().long().count()").await,
        json!(1),
        "a builder scope still counts"
    );
    assert_eq!(
        eval(
            &app,
            "await Book.where('title', 'Dune').orScope('long').newest().pluck('title')"
        )
        .await,
        json!(["Ulysses", "Dune"])
    );
    assert_eq!(eval(&app, "await Book.scope('long').exists()").await, json!(true));
    assert_eq!(eval(&app, "await User.admins().pluck('name')").await, json!(["Mia"]));
    assert_eq!(
        eval(
            &app,
            r#"await User.whereHas("books", q => q.scope("long")).pluck("name")"#
        )
        .await,
        json!(["Mia"])
    );
    assert_eq!(eval(&app, "await Book.published().count()").await, json!(0));

    let meta = eval(&app, "(await prybox.models()).find(m => m.name === 'Book').scopes").await;
    assert_eq!(meta, json!(["long", "published", "newest"]));

    assert_eq!(
        eval(&app, "await Book.long().sum('pages')").await,
        json!(730),
        "condition scopes work in aggregates"
    );
    assert_eq!(
        eval(&app, r#"await User.whereHas("books", q => q.long()).value("name")"#).await,
        json!("Mia")
    );
    let (code, report) = pry_json(&app, "await Book.newest().sum('pages')", &[]).await;
    assert_eq!(code, 1);
    assert!(
        report["error"]["message"].as_str().unwrap().contains("`newest`"),
        "{report}"
    );
    let (code, _) = pry_json(&app, "await User.pluck('password')", &[]).await;
    assert_eq!(code, 1, "secret columns stay hidden");

    let (code, report) = pry_json(&app, "await Book.scope('popular').count()", &[]).await;
    assert_eq!(code, 1);
    let message = report["error"]["message"].as_str().unwrap();
    assert!(message.contains("popular") && message.contains("long"), "{message}");

    let (code, report) = pry_json(&app, "await Book.long().deleteAll()", &["--read-only"]).await;
    assert_eq!(code, 3, "{report}");
    assert_eq!(eval(&app, "await Book.long().count()").await, json!(1));
    close_databases().await;
}

// -------------------------------------------------------------------------------------------------
// Other database connections
// -------------------------------------------------------------------------------------------------

const CREATE_EVENTS: &str = r#"await db.connection("reporting").execute(
    "create table events (id integer primary key autoincrement, name text not null, created_at text not null, updated_at text not null)"
)"#;

#[laravel::test(app = app::testing::create)]
async fn named_connections_query_beside_the_default(app: Application) {
    seed(&app).await;
    let connections = eval(&app, "await db.connections()").await;
    assert!(
        connections["connections"]
            .as_array()
            .unwrap()
            .contains(&json!("reporting")),
        "{connections}"
    );

    let script = format!(
        r#"{CREATE_EVENTS};
        const reporting = db.connection("reporting");
        await reporting.table("events").insert([{{ name: "signup" }}, {{ name: "login" }}]);
        await Event.create({{ name: "login" }});
        [
            await reporting.tables(),
            (await reporting.columns("events")).map(c => c.name),
            await reporting.table("events").where("name", "login").count(),
            await Event.where("name", "login").pluck("name"),
            await reporting.scalar("select count(*) from events where name = ?", ["signup"]),
            await reporting.driver(),
            (await db.tables()).includes("events"),
        ]"#
    );
    assert_eq!(
        eval(&app, &script).await,
        json!([
            ["events"],
            ["id", "name", "created_at", "updated_at"],
            2,
            ["login", "login"],
            1,
            "SQLite",
            false
        ])
    );

    let (code, report) = pry_json(&app, r#"await db.connection("reporting").table("nope").count()"#, &[]).await;
    assert_eq!(code, 1);
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .contains("`reporting` connection"),
        "{report}"
    );
    let (code, _) = pry_json(&app, r#"await db.connection("missing").tables()"#, &[]).await;
    assert_eq!(code, 1, "an unknown connection is an error");
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn named_connections_follow_the_guards(app: Application) {
    // The in-memory reporting database lives as long as the application, across these runs.
    eval(&app, CREATE_EVENTS).await;
    eval(&app, r#"await Event.create({ name: "kept" })"#).await;

    let (code, _) = pry_json(&app, r#"await Event.create({ name: "x" })"#, &["--read-only"]).await;
    assert_eq!(code, 3, "read-only covers every connection");
    let (code, _) = pry_json(
        &app,
        r#"await db.connection("reporting").execute("delete from events")"#,
        &["--read-only"],
    )
    .await;
    assert_eq!(code, 3);

    let (code, report) = pry_json(
        &app,
        r#"await Event.create({ name: "draft" }); await db.connection("reporting").execute("delete from events where name = 'kept'"); await Event.pluck("name")"#,
        &["--dry-run"],
    )
    .await;
    assert_eq!(code, 0, "{report}");
    assert_eq!(report["result"], json!(["draft"]), "the dry run sees its own writes");
    assert_eq!(
        eval(&app, "await Event.pluck('name')").await,
        json!(["kept"]),
        "and rolls them back on every connection"
    );

    // A connection the script names only at runtime, first inside a transaction, can't be covered...
    let (code, report) = pry_json(
        &app,
        r#"const name = ["arch", "ive"].join(""); await db.transaction(async () => db.connection(name).execute("create table t (x integer)"))"#,
        &["--dry-run"],
    )
    .await;
    assert_eq!(
        (code, report["error"]["name"].clone()),
        (3, json!("DryRunError")),
        "{report}"
    );
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .contains(r#"db.connection("archive")"#),
        "{report}"
    );

    let rolled_back = r#"await db.connection("reporting").transaction(async (c) => {
        await c.execute("insert into events (name, created_at, updated_at) values ('temp', '', '')");
        throw new Error("undo");
    }).catch(() => null);
    await Event.count()"#;
    assert_eq!(
        eval(&app, rolled_back).await,
        json!(1),
        "a script's transaction on a named connection rolls back"
    );
    close_databases().await;
}

// -------------------------------------------------------------------------------------------------
// Model methods, and models as arguments
// -------------------------------------------------------------------------------------------------

#[laravel::test(app = app::testing::create)]
async fn records_call_their_models_methods(app: Application) {
    seed(&app).await;
    let script = r#"
        const sam = await User.where("name", "Sam").first();
        const before = [await sam.displayName(), sam.is_admin];
        await sam.promote();
        [before, sam.is_admin, await sam.displayName(), (await User.find(sam.id)).is_admin, Object.keys(sam).includes("promote")]
    "#;
    assert_eq!(
        eval(&app, script).await,
        json!([["Sam", false], true, "Sam (admin)", true, false]),
        "a &mut self method updates the record in place; methods aren't fields"
    );
    assert_eq!(
        eval(&app, r#"(await User.byEmail("mia@example.com")).name"#).await,
        json!("Mia"),
        "an associated function"
    );
    assert_eq!(
        eval(&app, r#"await User.byEmail("nobody@example.com")"#).await,
        Json::Null
    );
    // A model a function returns is a record, with the model's methods...
    let script = r#"
        const mia = await User.byEmail("mia@example.com");
        const books = await Catalog.matching("u");
        [await mia.displayName(), typeof mia.promote, books.map((book) => book.title), typeof books[0].refresh, (await books[0].load("user")).user.name]
    "#;
    assert_eq!(
        eval(&app, script).await,
        json!(["Mia (admin)", "function", ["Dune", "Ulysses"], "function", "Sam"])
    );

    let (code, _) = pry_json(&app, "await (await User.first()).promote()", &["--read-only"]).await;
    assert_eq!(code, 3, "a method is a write unless marked read_only");
    let (code, report) = pry_json(&app, "await (await User.first()).displayName()", &["--read-only"]).await;
    assert_eq!(code, 0, "{report}");

    let methods = eval(
        &app,
        "(await prybox.models()).find(m => m.name === 'User').methods.map(m => [m.name, m.on, m.readOnly])",
    )
    .await;
    assert_eq!(
        methods,
        json!([
            ["displayName", "record", true],
            ["promote", "record", false],
            ["wrote", "record", true],
            ["sameAs", "record", true],
            ["byEmail", "model", true]
        ])
    );
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn models_pass_as_arguments_by_key_or_record(app: Application) {
    seed(&app).await;
    let script = r#"
        const dune = await Book.where("title", "Dune").first();
        const sam = await User.where("name", "Sam").first();
        [
            await titleOf(dune), await titleOf(dune.id),
            await greet(sam), await greet(sam.id), await greet(),
            await sam.wrote(dune), await sam.wrote((await Book.where("title", "Ulysses").first()).id),
            await Catalog.sameAuthor(dune),
        ]
    "#;
    assert_eq!(
        eval(&app, script).await,
        json!([
            "Dune",
            "Dune",
            "Hello, Sam",
            "Hello, Sam",
            "Hello, stranger",
            true,
            false,
            ["Emma"]
        ])
    );

    let (code, report) = pry_json(&app, "await titleOf(999999)", &[]).await;
    assert_eq!(code, 1);
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .contains("no `Book` with id 999999"),
        "{report}"
    );
    let (code, report) = pry_json(&app, r#"await titleOf({ title: "Dune" })"#, &[]).await;
    assert_eq!(code, 1);
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .contains("pass its id or a record"),
        "{report}"
    );
    close_databases().await;
}

// -------------------------------------------------------------------------------------------------
// Pages: chunk, chunkById, lazy
// -------------------------------------------------------------------------------------------------

#[laravel::test(app = app::testing::create)]
async fn chunk_by_id_backfills_while_changing_rows(app: Application) {
    seed(&app).await;
    eval(&app, "await Book.factory().count(7).create()").await;

    let backfill = r#"
        const pages = [];
        await Book.where("reindex_count", 0).chunkById(3, async (books, page) => {
            pages.push(books.length);
            for (const book of books) await book.update({ reindex_count: 1 });
        });
        [pages, await Book.where("reindex_count", 1).count()]
    "#;
    assert_eq!(
        eval(&app, backfill).await,
        json!([[3, 3, 3, 1], 10]),
        "updating the filtered column doesn't skip rows"
    );

    let delete = r#"
        await db.books.where("pages", "<", 1000).chunkById(2, async (rows) => {
            await db.books.whereIn("id", rows.map(r => r.id)).delete();
        });
        await db.books.where("pages", "<", 1000).count()
    "#;
    assert_eq!(
        eval(&app, delete).await,
        json!(0),
        "deleting the page's rows doesn't skip the next page"
    );
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn pages_stream_records_and_rows(app: Application) {
    seed(&app).await;
    let script = r#"
        const ids = [];
        for await (const book of Book.lazyByIdDesc(2)) {
            ids.push([book.id, typeof book.update]);
        }
        const firstTwo = [];
        for await (const row of db.books.select("id", "title").lazyById(1)) {
            firstTwo.push(row.title);
            if (firstTwo.length === 2) break;
        }
        const authors = [];
        await User.with("books").orderBy("id").chunk(1, async ([user]) => { authors.push([user.name, user.books.length]); });
        const stopped = await Book.chunkById(1, async () => false);
        const newestFirst = await Book.orderBy("id", "desc").pluck("id");
        [JSON.stringify(ids.map(([id]) => id)) === JSON.stringify(newestFirst), ids.every(([, kind]) => kind === "function"), firstTwo, authors, stopped]
    "#;
    assert_eq!(
        eval(&app, script).await,
        json!([true, true, ["Dune", "Emma"], [["Sam", 2], ["Mia", 1]], false])
    );

    let (code, report) = pry_json(&app, "await db.books.chunk(2, () => {})", &[]).await;
    assert_eq!(code, 1);
    assert!(
        report["error"]["message"].as_str().unwrap().contains("order_by"),
        "chunk needs an orderBy: {report}"
    );
    let (code, _) = pry_json(&app, "await Book.chunkById(0, () => {})", &[]).await;
    assert_eq!(code, 1);
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn pages_follow_the_guards_and_connections(app: Application) {
    seed(&app).await;
    let update = r#"await Book.chunkById(2, async (books) => { for (const b of books) await b.update({ pages: 1 }); }); await Book.where("pages", 1).count()"#;
    let (code, report) = pry_json(&app, update, &["--dry-run"]).await;
    assert_eq!((code, report["result"].clone()), (0, json!(3)), "{report}");
    assert_eq!(
        eval(&app, r#"await Book.where("pages", 1).count()"#).await,
        json!(0),
        "the dry run rolled the backfill back"
    );
    let (code, _) = pry_json(&app, update, &["--read-only"]).await;
    assert_eq!(code, 3);
    let (code, report) = pry_json(
        &app,
        "let n = 0; await Book.chunkById(1, async () => { n++; }); n",
        &["--read-only"],
    )
    .await;
    assert_eq!(
        (code, report["result"].clone()),
        (0, json!(3)),
        "reading pages is fine: {report}"
    );

    let (code, _) = pry_json(
        &app,
        "await Book.chunkById(1, async () => { await sleep(5000); })",
        &["--timeout", "1"],
    )
    .await;
    assert_eq!(code, 124, "the timeout stops a paging loop");
    assert_eq!(
        eval(&app, "await Book.count()").await,
        json!(3),
        "and the session carries on"
    );

    let reporting = format!(
        r#"{CREATE_EVENTS};
        await Event.create({{ name: "a" }}); await Event.create({{ name: "b" }});
        const names = [];
        for await (const row of db.connection("reporting").table("events").lazyById(1)) names.push(row.name);
        for await (const event of Event.lazyByIdDesc()) names.push(event.name);
        names"#
    );
    assert_eq!(eval(&app, &reporting).await, json!(["a", "b", "b", "a"]));
    close_databases().await;
}

// -------------------------------------------------------------------------------------------------
// Requests to the app's own routes
// -------------------------------------------------------------------------------------------------

#[laravel::test(app = app::testing::create)]
async fn requests_reach_the_apps_routes_in_process(app: Application) {
    seed(&app).await;
    let script = r#"
        const sam = await User.where("name", "Sam").first();
        const books = await app.get("/api/books");
        const me = await app.get("/api/me", { as: sam });
        const byKey = await app.get("/api/me", { as: sam.id });
        const created = await app.post("/api/books", { title: "Children of Dune", pages: 444 }, { as: sam });
        const invalid = await app.post("/api/books", { title: "" }, { as: sam });
        const missing = await app.get("/nope");
        [
            [books.status, books.ok, books.body, books.headers["content-type"]],
            [me.status, me.body.name, me.body.id === sam.id, byKey.body.id === sam.id],
            [created.status, created.body.title, (await Book.where("title", "Children of Dune").first()).user_id === sam.id],
            [invalid.status, invalid.error],
            [missing.status, missing.ok],
        ]
    "#;
    assert_eq!(
        eval(&app, script).await,
        json!([
            [200, true, ["Dune", "Emma", "Ulysses"], "application/json"],
            [200, "Sam", true, true],
            [201, "Children of Dune", true],
            [422, "The title field is required."],
            [404, false],
        ])
    );

    let (code, report) = pry_json(&app, r#"await app.get("/api/me", { as: await Book.first() })"#, &[]).await;
    assert_eq!(code, 1);
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .contains("`Book` can't sign in"),
        "{report}"
    );
    let (code, _) = pry_json(&app, r#"await app.request("BREW", "/api/books")"#, &[]).await;
    assert_eq!(code, 0, "an unusual method still reaches the router");
    close_databases().await;
}

/// An application on a database file of its own, migrated, without the test transaction that
/// `refresh_database` wraps around each test: a request's queries run on a connection of their
/// own, which that transaction's single connection would keep waiting.
async fn app_on_a_database_file(name: &str) -> Application {
    let file = std::env::temp_dir().join(format!("prybox-{name}-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&file);
    let url = sqlite_url(&file);
    let app = app::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([
            ("APP_ENV", "testing"),
            ("BCRYPT_ROUNDS", "4"),
            ("CACHE_STORE", "database"),
            ("QUEUE_CONNECTION", "database"),
            ("SESSION_DRIVER", "memory"),
            ("OTEL_SDK_DISABLED", "true"),
            ("DATABASE_URL", url.as_str()),
            ("REPORTING_DATABASE_URL", "sqlite::memory:"),
        ])
        .create();
    let migrated = app.command_args(["migrate"]).await;
    assert_eq!(migrated.exit_code(), 0, "{}", migrated.error_output());
    app
}

#[laravel::test]
async fn requests_follow_the_guards() {
    let app = app_on_a_database_file("requests").await;
    seed(&app).await;
    let (code, report) = pry_json(&app, r#"(await app.get("/api/books")).status"#, &["--read-only"]).await;
    assert_eq!(
        (code, report["result"].clone()),
        (0, json!(200)),
        "GET requests read: {report}"
    );
    let (code, _) = pry_json(
        &app,
        r#"await app.post("/api/books", { title: "x" }, { as: 1 })"#,
        &["--read-only"],
    )
    .await;
    assert_eq!(code, 3, "other methods may write anywhere");
    let (code, _) = pry_json(
        &app,
        r#"await app.post("/api/books", { title: "x" }, { as: 1 })"#,
        &["--dry-run"],
    )
    .await;
    assert_eq!(code, 3);

    for mode in ["--read-only", "--dry-run"] {
        let (code, report) = pry_json(
            &app,
            r#"const r = await app.get("/api/books/reindex"); [r.status, r.error]"#,
            &[mode],
        )
        .await;
        assert_eq!(code, 0, "{report}");
        assert_eq!(report["result"][0], json!(500), "{report}");
        let message = report["result"][1].as_str().unwrap();
        assert!(
            message.contains("read-only") || message.contains("requests run outside the dry run"),
            "{mode}: {message}"
        );
    }
    assert_eq!(
        eval(&app, r#"await Book.sum("reindex_count")"#).await,
        json!(0),
        "no request's write got through"
    );

    let (code, report) = pry_json(&app, r#"(await app.get("/api/books/reindex")).body"#, &[]).await;
    assert_eq!(
        (code, report["result"].clone()),
        (0, json!({ "updated": 3 })),
        "a normal session's requests write: {report}"
    );
}

// -------------------------------------------------------------------------------------------------
// Events and notifications, found by `prybox::discover!()`
// -------------------------------------------------------------------------------------------------

#[laravel::test(app = app::testing::create)]
async fn events_dispatch_by_name_to_their_listeners(app: Application) {
    seed(&app).await;
    let names = eval(&app, "(await events.list()).map(e => e.name)").await;
    assert_eq!(
        names,
        json!(["BookPublished", "MaintenanceStarted", "ReindexRequested"]),
        "derived Event, and the types listeners take"
    );

    let script = r#"
        const dune = await Book.where("title", "Dune").first();
        await events.dispatch("BookPublished", { book: dune });          // a record for a model field
        await events.dispatch("BookPublished", { book: (await Book.where("title", "Emma").first()).id });
        await events.dispatch("ReindexRequested", { book_ids: [dune.id] });   // a Deserialize event
        [await Book.whereNotNull("published_at").orderBy("id").pluck("title"), (await Book.find(dune.id)).reindex_count]
    "#;
    assert_eq!(
        eval(&app, script).await,
        json!([["Dune", "Emma"], 1]),
        "the listeners ran"
    );

    for (script, expected) in [
        (
            r#"await events.dispatch("MaintenanceStarted")"#,
            "derive `laravel::queue::Queueable` or `serde::Deserialize`",
        ),
        (
            r#"await events.dispatch("BookPublished", { book: 999999 })"#,
            "BookPublished",
        ),
        (r#"await events.dispatch("Nope")"#, "Events: BookPublished"),
    ] {
        let (code, report) = pry_json(&app, script, &[]).await;
        assert_eq!(code, 1, "{script}");
        assert!(
            report["error"]["message"].as_str().unwrap().contains(expected),
            "{script}: {report}"
        );
    }

    let (code, _) = pry_json(
        &app,
        r#"await events.dispatch("ReindexRequested", { book_ids: [1] })"#,
        &["--read-only"],
    )
    .await;
    assert_eq!(code, 3, "listeners may do anything, so read-only refuses");
    let (code, _) = pry_json(
        &app,
        r#"await events.dispatch("ReindexRequested", { book_ids: [1] })"#,
        &["--dry-run"],
    )
    .await;
    assert_eq!(code, 3);
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn notifications_send_or_queue_by_name(app: Application) {
    seed(&app).await;
    assert_eq!(
        eval(&app, "await notifications.list()").await,
        json!([{ "name": "ReadingReminder", "notifiable": "User", "path": "app::notifications::ReadingReminder" }])
    );
    let script = r#"
        const sam = await User.where("name", "Sam").first();
        const dune = await Book.where("title", "Dune").first();
        [
            await sam.notify("ReadingReminder", { book: dune }),
            await notify([sam, (await User.where("name", "Mia").first()).id], "ReadingReminder", { book: dune.id }),
            await notify(sam, "ReadingReminder", { book: dune }, { queue: true }),
            await db.scalar("select count(*) from jobs"),
        ]
    "#;
    assert_eq!(
        eval(&app, script).await,
        json!([1, 2, 1, 1]),
        "sent to one and to two, then queued as a delivery job"
    );

    let (code, report) = pry_json(&app, r#"await notify(1, "ReadingReminder", {})"#, &[]).await;
    assert_eq!(code, 1);
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .contains("missing field `book`"),
        "{report}"
    );
    let (code, report) = pry_json(
        &app,
        r#"await notify(await Book.first(), "ReadingReminder", { book: 1 })"#,
        &[],
    )
    .await;
    assert_eq!(code, 1);
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .contains("doesn't notify a `Book`"),
        "{report}"
    );

    let (code, report) = pry_json(
        &app,
        r#"await notify(await User.first(), "ReadingReminder", { book: await Book.first() })"#,
        &["--dry-run"],
    )
    .await;
    assert_eq!(code, 0, "{report}");
    assert!(
        report["effects"]["notifications"][0]
            .as_str()
            .unwrap()
            .contains("ReadingReminder sent by mail to"),
        "recorded, not sent: {report}"
    );
    let (code, report) = pry_json(&app, r#"await notify(await User.first(), "ReadingReminder", { book: await Book.first() }, { queue: true }); await db.scalar("select count(*) from jobs")"#, &["--dry-run"]).await;
    assert_eq!(
        (code, report["result"].clone()),
        (0, json!(1)),
        "queueing is allowed, and its job waits for a commit that the dry run never makes: {report}"
    );
    assert_eq!(
        eval(&app, r#"await db.scalar("select count(*) from jobs")"#).await,
        json!(1)
    );
    close_databases().await;
}

// -------------------------------------------------------------------------------------------------
// Joins, groups, aggregates, raw fragments, withCount
// -------------------------------------------------------------------------------------------------

#[laravel::test(app = app::testing::create)]
async fn table_queries_join_and_group(app: Application) {
    seed(&app).await;
    eval(
        &app,
        r#"await User.create({ name: "Reader", email: "reader@example.com", password: "secret" })"#,
    )
    .await;
    let script = r#"
        const authors = await db.books.join("users", "users.id", "books.user_id")
            .select("books.title", "users.name as author").orderBy("books.id").get();
        const totals = await db.books.join("users as u", "u.id", "books.user_id")
            .groupBy("u.name").select("u.name", db.count("books.id").as("books"), db.sum("pages").as("pages"))
            .orderBy("u.name").get();
        const prolific = await db.books.join("users as u", "u.id", "books.user_id").groupBy("u.name")
            .select("u.name", db.count().as("books")).having("books", ">", 1).pluck("name");
        const byAggregate = await db.books.groupBy("user_id").select("user_id").having(db.sum("pages"), ">", 700).orHaving(db.count(), ">", 5).count();
        const readers = await db.users.leftJoin("books", "books.user_id", "users.id").whereNull("books.id").pluck("users.name");
        const raw = await db.books.selectRaw("count(*) as total").whereRaw("pages > 350").first();
        const longest = await db.books.orderByRaw("length(title)", "desc").value("title");
        const owners = await db.books.select("user_id").distinct().count();
        [authors.map(b => [b.title, b.author]), totals, prolific, byAggregate, readers, raw, longest, owners]
    "#;
    assert_eq!(
        eval(&app, script).await,
        json!([
            [["Dune", "Sam"], ["Emma", "Sam"], ["Ulysses", "Mia"]],
            [{ "name": "Mia", "books": 1, "pages": 730 }, { "name": "Sam", "books": 2, "pages": 712 }],
            ["Sam"],
            2,
            ["Reader"],
            { "total": 2 },
            "Ulysses",
            2,
        ])
    );

    let sql = eval(
        &app,
        r#"(await db.books.join("users", "users.id", "books.user_id").groupBy("users.name").toSql()).sql"#,
    )
    .await;
    let sql = sql.as_str().unwrap();
    let sql = sql.replace(['`', '"'], "");
    assert!(
        sql.contains("inner join users on users.id = books.user_id") && sql.contains("group by users.name"),
        "{sql}"
    );

    for (script, expected) in [
        (
            r#"await db.books.join("users", "users.id", "books.nope").get()"#,
            "`books` has no column `nope`",
        ),
        (
            r#"await db.books.join("users", "users.id", "books.user_id").where("u.name", "x").get()"#,
            "no table `u` in this query",
        ),
        (
            r#"await db.books.join("users", "users.id", "books.user_id").update({ title: "x" })"#,
            "joins, groups, and distinct are for reading",
        ),
        (
            r#"await User.join("books", "books.user_id", "users.id").get()"#,
            "can't join",
        ),
        (
            r#"await db.books.groupBy("user_id").having("user_id", "~", 1).get()"#,
            "unsupported operator",
        ),
    ] {
        let (code, report) = pry_json(&app, script, &[]).await;
        assert_eq!(code, 1, "{script}");
        assert!(
            report["error"]["message"].as_str().unwrap().contains(expected),
            "{script}: {report}"
        );
    }
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn model_queries_count_relations(app: Application) {
    seed(&app).await;
    let script = r#"
        const users = await User.withCount("books").orderBy("id").get();
        const pages = [];
        await User.withCount("books").chunkById(1, async ([user]) => { pages.push(user.books_count); });
        const authors = await Book.withCount("user").orderBy("id").pluck("title");
        [users.map(u => [u.name, u.books_count, typeof u.promote]), pages, (await Book.withCount("user").first()).user_count, authors.length]
    "#;
    assert_eq!(
        eval(&app, script).await,
        json!([[["Sam", 2, "function"], ["Mia", 1, "function"]], [2, 1], 1, 3])
    );

    let (code, report) = pry_json(&app, r#"await User.withCount("posts").get()"#, &[]).await;
    assert_eq!(code, 1);
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .contains("no relation `posts`"),
        "{report}"
    );
    close_databases().await;
}

// -------------------------------------------------------------------------------------------------
// config(): every section, with secrets hidden
// -------------------------------------------------------------------------------------------------

#[laravel::test(app = app::testing::create)]
async fn config_shows_every_section_without_secrets(app: Application) {
    let sections = eval(&app, "Object.keys(await config())").await;
    for section in [
        "app",
        "cache",
        "database",
        "filesystems",
        "mail",
        "queue",
        "session",
        "payments",
        "demo",
    ] {
        assert!(
            sections.as_array().unwrap().contains(&json!(section)),
            "{section} in {sections}"
        );
    }
    let script = r#"[
        await config("database.connections.reporting.max_connections"),
        await config(`database.connections.${await config("database.default")}.source`),
        await config("cache.default"),
        await config("payments"),
        typeof (await config("mail.mailers")),
    ]"#;
    assert_eq!(
        eval(&app, script).await,
        json!([
            1,
            "Url([redacted])",
            "database",
            { "provider": "stripe", "api_key": "[redacted]", "webhook_url": "https://[redacted]@payments.example.com/in", "retries": 3 },
            "object",
        ]),
        "Laravel's own redaction for its sections; secret-looking names and URL credentials for the app's"
    );
    let everything = eval(&app, "JSON.stringify(await config())").await;
    assert!(
        !everything.as_str().unwrap().contains("sk_test_123"),
        "the API key never shows"
    );

    let (code, report) = pry_json(&app, r#"await config("payments.nope")"#, &[]).await;
    assert_eq!(code, 1);
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .contains("It has: provider, api_key"),
        "{report}"
    );
    close_databases().await;
}

// -------------------------------------------------------------------------------------------------
// Production defaults, and what the database itself enforces
// -------------------------------------------------------------------------------------------------

#[laravel::test]
async fn production_starts_read_only() {
    let file = std::env::temp_dir().join(format!("prybox-production-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&file);
    let url = sqlite_url(&file);
    let app = app::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([
            ("APP_ENV", "production"),
            ("BCRYPT_ROUNDS", "4"),
            ("CACHE_STORE", "database"),
            ("QUEUE_CONNECTION", "database"),
            ("SESSION_DRIVER", "memory"),
            ("OTEL_SDK_DISABLED", "true"),
            ("DATABASE_URL", url.as_str()),
            ("REPORTING_DATABASE_URL", "sqlite::memory:"),
        ])
        .with_providers(|providers| {
            providers.add(app::prybox().audit_log(prybox::AuditLog::Off).build());
        })
        .create();
    let migrated = app.command_args(["migrate", "--force"]).await;
    assert_eq!(
        migrated.exit_code(),
        0,
        "{}{}",
        migrated.output(),
        migrated.error_output()
    );
    let (code, report) = pry_json(
        &app,
        r#"await db.users.insert({ name: "x", email: "x@example.com", password: "x" })"#,
        &[],
    )
    .await;
    assert_eq!(code, 3, "production starts read-only: {report}");
    assert_eq!(report["mode"], json!("read-only"));
    let (code, report) = pry_json(
        &app,
        r#"await User.create({ name: "x", email: "x@example.com", password: "x" }); await User.count()"#,
        &["--write"],
    )
    .await;
    assert_eq!(
        (code, report["result"].clone()),
        (0, json!(1)),
        "--write opts in: {report}"
    );
}

#[laravel::test(app = app::testing::create)]
async fn databases_enforce_the_session_modes(app: Application) {
    seed(&app).await;
    let driver = eval(&app, "await db.driver()").await;
    let (setting, expected) = match driver.as_str().unwrap() {
        "PostgreSQL" => ("show transaction_read_only", json!("on")),
        "SQLite" => ("pragma query_only", json!(1)),
        // MySQL and MariaDB can't make a transaction read-only once it has begun...
        _ => ("select 1", json!(1)),
    };
    let (code, report) = pry_json(&app, &format!("await db.scalar({setting:?})"), &["--read-only"]).await;
    assert_eq!(
        (code, report["result"].clone()),
        (0, expected),
        "read-only, in the database: {report}"
    );
    // ...on named connections as well: `reporting` is SQLite in every run...
    let (code, report) = pry_json(
        &app,
        r#"await db.connection("reporting").scalar("pragma query_only")"#,
        &["--read-only"],
    )
    .await;
    assert_eq!(
        (code, report["result"].clone()),
        (0, json!(1)),
        "read-only, on a named connection: {report}"
    );
    let (code, report) = pry_json(
        &app,
        r#"await db.connection("reporting").scalar("pragma query_only(0)")"#,
        &["--read-only"],
    )
    .await;
    assert_eq!(code, 3, "a pragma that sets with parentheses is a write: {report}");
    // Laravel's own `like .. escape '\'` on SQLite, which named-connection schema reads use...
    let (code, report) = pry_json(
        &app,
        r#"Array.isArray(await db.connection("reporting").tables())"#,
        &["--read-only"],
    )
    .await;
    assert_eq!((code, report["result"].clone()), (0, json!(true)), "{report}");
    // ...and a comment in raw SQL is fine.
    let (code, report) = pry_json(&app, r#"await db.scalar("select 1 -- note")"#, &["--read-only"]).await;
    assert_eq!((code, report["result"].clone()), (0, json!(1)), "{report}");

    let timeout = match driver.as_str().unwrap() {
        "PostgreSQL" => Some(("show statement_timeout", json!("5s"))),
        "MySQL" => Some(("select @@SESSION.max_execution_time", json!(5000))),
        "MariaDB" => Some(("select @@SESSION.max_statement_time", json!(5.0))),
        _ => None,
    };
    if let Some((query, expected)) = timeout {
        let (code, report) = pry_json(
            &app,
            &format!("await db.scalar({query:?})"),
            &["--dry-run", "--timeout", "5"],
        )
        .await;
        assert_eq!(code, 0, "{report}");
        let same = match (&report["result"], &expected) {
            (Json::Number(got), Json::Number(want)) => got.as_f64() == want.as_f64(),
            (got, want) => got == want,
        };
        assert!(same, "the timeout, on the server: {report}, expected {expected}");
    }

    // What a read-only session set on its connection doesn't outlive it...
    for _ in 0..3 {
        eval(&app, "await db.scalar('select count(*) from books')").await;
        let (code, report) = pry_json(&app, "await db.scalar('select count(*) from books')", &["--read-only"]).await;
        assert_eq!(code, 0, "{report}");
        assert_eq!(
            eval(&app, r#"await db.books.where("title", "Dune").update({ pages: 413 })"#).await,
            json!(1)
        );
    }
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn evaluations_own_the_work_they_start(app: Application) {
    seed(&app).await;
    // Work started without `await` finishes inside the evaluation, under its mode...
    let insert = r#"db.books.insert({ user_id: (await User.first()).id, title: "Unawaited", pages: 1 }); "ok""#;
    let (code, report) = pry_json(&app, insert, &["--dry-run"]).await;
    assert_eq!(code, 0, "{report}");
    assert_eq!(
        eval(&app, r#"await db.books.where("title", "Unawaited").count()"#).await,
        json!(0),
        "rolled back with the dry run"
    );
    let (code, _) = pry_json(&app, insert, &["--write"]).await;
    assert_eq!(code, 0);
    assert_eq!(
        eval(&app, r#"await db.books.where("title", "Unawaited").count()"#).await,
        json!(1),
        "kept in a normal run"
    );

    // ...and a timeout during a query ends the evaluation instead of waiting on it for good,
    // in a read-only session too, whose transaction the query holds.
    let driver = eval(&app, "await db.driver()").await;
    if driver == json!("SQLite") {
        let slow =
            "with recursive c(x) as (select 1 union all select x + 1 from c where x < 2000000) select count(*) from c";
        let (code, report) = pry_json(
            &app,
            &format!("await db.query({slow:?})"),
            &["--read-only", "--timeout", "0.2"],
        )
        .await;
        assert_eq!(
            (code, report["error"]["name"].clone()),
            (124, json!("TimeoutError")),
            "{report}"
        );
        let race = format!("await Promise.race([db.query({slow:?}), sleep(50).then(() => \"gave up\")])");
        let (code, report) = pry_json(&app, &race, &["--read-only"]).await;
        assert_eq!((code, report["result"].clone()), (0, json!("gave up")), "{report}");
    }
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn sessions_keep_their_transactions(app: Application) {
    seed(&app).await;
    let (code, _) = pry_json(&app, r#"await db.execute("COMMIT")"#, &["--read-only"]).await;
    assert_eq!(code, 3);
    let (code, report) = pry_json(&app, r#"await db.execute("COMMIT")"#, &["--dry-run"]).await;
    assert_eq!(code, 3, "{report}");
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .contains("would end the session's transaction"),
        "{report}"
    );
    let (code, report) = pry_json(&app, r#"await db.query("rollback")"#, &["--dry-run"]).await;
    assert_eq!(code, 3, "{report}");

    // A dry run's writes stay rolled back...
    let (code, _) = pry_json(&app, r#"await db.books.where("title", "Dune").update({ pages: 1 }); await db.transaction(async () => { await db.books.where("title", "Emma").update({ pages: 1 }); })"#, &["--dry-run"]).await;
    assert_eq!(code, 0);
    assert_eq!(
        eval(&app, r#"await db.books.where("pages", 1).count()"#).await,
        json!(0)
    );

    // A caught failing statement leaves the rest of the script running, on PostgreSQL too, whose
    // transaction one failure would otherwise abort...
    for mode in ["--read-only", "--dry-run"] {
        let script =
            r#"try { await db.query("select no_such_column from users") } catch (e) {} await db.users.count() >= 0"#;
        let (code, report) = pry_json(&app, script, &[mode]).await;
        assert_eq!((code, report["result"].clone()), (0, json!(true)), "{mode}: {report}");
    }

    // The guard reads one statement at a time, so it refuses a second one that could commit...
    let (code, report) = pry_json(
        &app,
        r#"await db.books.where("title", "Dune").update({ pages: 999 }); await db.query("select 1 as n; commit")"#,
        &["--dry-run"],
    )
    .await;
    assert_eq!(code, 3, "{report}");
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .contains("more than one statement"),
        "{report}"
    );
    let (code, _) = pry_json(&app, r#"await db.query("select '\'; commit; --'")"#, &["--read-only"]).await;
    assert_eq!(code, 3, "a backslash in a string doesn't hide the second statement");
    assert_eq!(
        eval(&app, r#"await db.books.where("pages", 999).count()"#).await,
        json!(0)
    );

    // ...and a statement whose effect outlives the rollback, such as a SQLite setting.
    let (code, report) = pry_json(&app, r#"await db.execute("pragma user_version = 7")"#, &["--dry-run"]).await;
    assert_eq!(code, 3, "{report}");

    // ...and on MySQL and MariaDB, which commit before DDL, a dry run refuses it.
    let driver = eval(&app, "await db.driver()").await;
    let (code, report) = pry_json(
        &app,
        r#"await db.execute("create table dry_run_probe (x integer)")"#,
        &["--dry-run"],
    )
    .await;
    if matches!(driver.as_str().unwrap(), "MySQL" | "MariaDB") {
        assert_eq!(code, 3, "{report}");
        assert!(
            report["error"]["message"]
                .as_str()
                .unwrap()
                .contains("only data reads and writes"),
            "{report}"
        );
        // Their settings outlive the rollback, and `autocommit` can commit...
        let (code, report) = pry_json(&app, r#"await db.execute("SET autocommit = 0")"#, &["--dry-run"]).await;
        assert_eq!(code, 3, "{report}");
    } else {
        assert_eq!(code, 0, "{report}");
        assert!(
            !eval(&app, "await db.tables()")
                .await
                .as_array()
                .unwrap()
                .contains(&json!("dry_run_probe")),
            "the DDL rolled back"
        );
    }
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn large_integers_stay_exact(app: Application) {
    // On the in-memory reporting database, so the large ID doesn't move a shared table's
    // auto-increment counter for other tests on MySQL...
    let script = format!(
        r#"{CREATE_EVENTS};
        await db.connection("reporting").table("events").insert({{ id: "9007199254740993", name: "Big" }});
        const row = await db.connection("reporting").table("events").where("name", "Big").first();
        const model = await Event.find("9007199254740993");
        await model.update({{ name: "Bigger" }});
        [row.id, model.id, model.name, (await Event.find(row.id)).name, await db.connection("reporting").table("events").where("id", row.id).count()]"#
    );
    assert_eq!(
        eval(&app, &script).await,
        json!(["9007199254740993", "9007199254740993", "Bigger", "Bigger", 1]),
        "a 64-bit ID past 2^53 crosses as its exact digits, and works as a key"
    );
    // A job's i64 field takes such an ID too...
    let (code, report) = pry_json(
        &app,
        r#"await queue.dispatch("ReindexBook", { book_id: "9007199254740993" })"#,
        &[],
    )
    .await;
    assert_eq!(code, 0, "{report}");
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn json_output_caps_long_lists(app: Application) {
    seed(&app).await;
    let (code, report) = pry_json(
        &app,
        r#"({ books: await db.books.orderBy("id").pluck("title"), count: 3 })"#,
        &["--max-rows", "2"],
    )
    .await;
    assert_eq!(code, 0);
    assert_eq!(report["result"], json!({ "books": ["Dune", "Emma"], "count": 3 }));
    assert_eq!(
        report["truncated"],
        json!([{ "path": "result.books", "total": 3, "shown": 2 }])
    );
    assert!(report["hint"].as_str().unwrap().contains("--max-rows"));

    let (_, report) = pry_json(&app, r#"await db.books.pluck("title")"#, &[]).await;
    assert!(report.get("truncated").is_none(), "short lists are whole");
    let (_, report) = pry_json(&app, r#"Array.from({ length: 250 }, (_, i) => i)"#, &[]).await;
    assert_eq!(
        report["result"].as_array().unwrap().len(),
        prybox::headless::DEFAULT_MAX_ROWS,
        "{}",
        report["truncated"]
    );
    let (_, report) = pry_json(
        &app,
        r#"Array.from({ length: 250 }, (_, i) => i)"#,
        &["--max-rows", "0"],
    )
    .await;
    assert_eq!(report["result"].as_array().unwrap().len(), 250, "0 shows everything");
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn sessions_read_table_details_as_scripts_use_them(app: Application) {
    let session = Session::start(&app, SessionOptions::default()).await.unwrap();
    assert!(
        session.schema().table("books").is_some(),
        "the tables are known from the start"
    );
    assert!(
        session.schema().tables.iter().all(|table| !table.loaded),
        "but not their columns: one query to start"
    );

    let counted = session
        .eval(r#"await db.books.join("users", "users.id", "books.user_id").where("title", "x").count()"#)
        .await;
    assert!(counted.result.is_ok(), "{:?}", counted.result.err());
    let schema = session.schema();
    assert!(
        schema.table("books").unwrap().loaded && schema.table("users").unwrap().loaded,
        "the query's tables, joined ones too"
    );
    assert!(!schema.table("jobs").unwrap().loaded, "and no others");

    let typo = session.eval(r#"await db.books.where("titel", "x").count()"#).await;
    assert!(
        typo.result.unwrap_err().message().contains("did you mean `title`"),
        "the checks still work"
    );

    session.load_schema().await;
    assert!(session.schema().tables.iter().all(|table| table.loaded));
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn dry_runs_record_what_would_leave_the_building(app: Application) {
    seed(&app).await;
    // A model hook emails the author, the script notifies and posts: all recorded, none sent...
    let script = r#"
        const dune = await Book.where("title", "Dune").first();
        await notify(await User.first(), "ReadingReminder", { book: dune });
        await dune.delete();
        await http.post("https://hooks.example.test/books", { id: dune.id });
        (await http.get("https://hooks.example.test/books")).status
    "#;
    let (code, report) = pry_json(&app, script, &["--dry-run"]).await;
    assert_eq!(
        (code, report["result"].clone()),
        (0, json!(200)),
        "an empty 200 stands in for the response: {report}"
    );
    let effects = &report["effects"];
    assert!(
        effects["mail"][0].as_str().unwrap().contains("\"Dune was removed\""),
        "the hook's email: {report}"
    );
    assert!(
        effects["notifications"][0]
            .as_str()
            .unwrap()
            .starts_with("app::notifications::ReadingReminder sent"),
        "{report}"
    );
    assert_eq!(
        effects["http"],
        json!([
            { "method": "POST", "url": "https://hooks.example.test/books" },
            { "method": "GET", "url": "https://hooks.example.test/books" },
        ])
    );
    assert_eq!(
        eval(&app, r#"await Book.where("title", "Dune").count()"#).await,
        json!(1),
        "and the delete rolled back"
    );

    // Without a dry run there's nothing to report, and read-only still refuses sending...
    let (_, report) = pry_json(&app, "1", &[]).await;
    assert!(report.get("effects").is_none(), "{report}");
    let (code, _) = pry_json(
        &app,
        r#"await http.post("https://hooks.example.test/books", {})"#,
        &["--read-only"],
    )
    .await;
    assert_eq!(code, 3);
    close_databases().await;
}

// -------------------------------------------------------------------------------------------------
// --serve: one session, many scripts, as JSON lines
// -------------------------------------------------------------------------------------------------

/// Run the demo's binary with `args`, feeding `input` on stdin, against its own migrated
/// database file. Returns stdout's lines as JSON, and the exit code.
fn run_binary(name: &str, args: &[&str], input: &str, envs: &[(&str, &str)]) -> (Vec<Json>, i32) {
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    let file = std::env::temp_dir().join(format!("prybox-bin-{name}-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&file);
    let url = sqlite_url(&file);
    let binary = env!("CARGO_BIN_EXE_demo-app");
    let command = |args: &[&str]| {
        let mut command = Command::new(binary);
        command
            .args(args)
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .env("DB_CONNECTION", "sqlite")
            .env("DATABASE_URL", &url)
            .env("APP_ENV", "local")
            .env("REPORTING_DATABASE_URL", "sqlite::memory:")
            .envs(envs.iter().copied());
        command
    };
    let migrated = command(&["migrate", "--force"]).output().unwrap();
    assert!(
        migrated.status.success(),
        "{}",
        String::from_utf8_lossy(&migrated.stderr)
    );

    let mut child = command(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    let output = child.wait_with_output().unwrap();
    let lines = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|error| panic!("not JSON ({error}): {line}")))
        .collect();
    (lines, output.status.code().unwrap_or(-1))
}

#[test]
fn serve_runs_scripts_in_one_session() {
    let input = [
        r#"{"id": 1, "code": "await User.create({ name: \"Ann\", email: \"ann@example.com\", password: \"x\" }); const n = await User.count(); n"}"#,
        r#"{"id": "two", "code": "n + 1"}"#,
        r#"{"id": 3, "code": "await db.users.where(\"name\", \"Ann\").update({ name: \"Bob\" })", "mode": "read-only"}"#,
        r#"{"id": 4, "code": "await User.count()", "mode": "normal"}"#,
        "not json",
        r#"{"id": 5, "op": "reset"}"#,
        r#"{"id": 6, "code": "typeof n"}"#,
        r#"{"id": 7, "code": "Array.from({ length: 5 }, (_, i) => i)", "maxRows": 2}"#,
        r#"{"id": 8, "code": "await new Promise(() => {})", "timeout": 0.2}"#,
        r#"{"id": "d", "op": "describe"}"#,
        r#"{"id": 9, "op": "quit"}"#,
        r#"{"id": 10, "code": "1"}"#,
    ]
    .join("\n");
    let (lines, code) = run_binary("serve", &["pry", "--serve"], &input, &[]);
    assert_eq!(code, 0);
    let ready = &lines[0];
    assert_eq!(
        (ready["ready"].clone(), ready["v"].clone(), ready["mode"].clone()),
        (json!(true), json!(1), json!("normal"))
    );

    let answers = &lines[1..];
    assert_eq!(
        answers.len(),
        11,
        "one line per request, and nothing after quit: {answers:#?}"
    );
    assert_eq!(
        (answers[0]["id"].clone(), answers[0]["result"].clone()),
        (json!(1), json!(1))
    );
    assert_eq!(
        (answers[1]["id"].clone(), answers[1]["result"].clone()),
        (json!("two"), json!(2)),
        "variables carry over"
    );
    assert_eq!(
        (answers[2]["ok"].clone(), answers[2]["mode"].clone()),
        (json!(false), json!("read-only")),
        "a request can tighten the mode"
    );
    assert_eq!(
        answers[3]["result"],
        json!(1),
        "the read-only request changed nothing, and normal is allowed here"
    );
    assert_eq!(answers[4]["error"]["name"], json!("ProtocolError"));
    assert_eq!(answers[5]["ok"], json!(true));
    assert_eq!(answers[6]["result"], json!("undefined"), "reset forgets variables");
    assert_eq!(answers[7]["truncated"][0]["shown"], json!(2));
    assert_eq!(answers[8]["error"]["name"], json!("TimeoutError"), "{}", answers[8]);
    assert_eq!(answers[9]["id"], json!("d"));
    assert!(
        answers[9]["result"]["models"]
            .as_array()
            .is_some_and(|models| !models.is_empty()),
        "describe, over the protocol"
    );
    assert_eq!(answers[10]["id"], json!(9));
    let first = answers[0].as_object().unwrap().keys().next().cloned();
    assert_eq!(first.as_deref(), Some("id"), "the id comes first");
}

#[test]
fn serve_never_loosens_its_starting_mode() {
    let input = [
        r#"{"id": 1, "code": "await db.users.count()", "mode": "normal"}"#,
        r#"{"id": 2, "code": "await db.users.count()", "mode": "dry-run"}"#,
        r#"{"id": 3, "code": "await db.users.insert({ name: \"x\", email: \"x@example.com\", password: \"x\" })"}"#,
    ]
    .join("\n");
    let (lines, code) = run_binary("serve-ro", &["pry", "--serve"], &input, &[("APP_ENV", "production")]);
    assert_eq!(code, 0);
    assert_eq!(lines[0]["mode"], json!("read-only"), "production starts read-only");
    assert!(
        lines[1]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("can't loosen it"),
        "{}",
        lines[1]
    );
    assert!(
        lines[2]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("can't loosen it"),
        "{}",
        lines[2]
    );
    assert_eq!(lines[3]["error"]["name"], json!("ReadOnlyError"));
}

#[test]
fn serve_keeps_stricter_requests_in_their_own_session() {
    // Code a read-only request left pending never resumes under the server's looser mode...
    let input = [
        r#"{"id": 1, "mode": "read-only", "code": "var resume; var later = new Promise(r => { resume = r }).then(async () => (await prybox.describe()).mode); 1"}"#,
        r#"{"id": 2, "code": "typeof resume"}"#,
        r#"{"id": 3, "mode": "read-only", "code": "resume(); await later"}"#,
    ]
    .join("\n");
    let (lines, code) = run_binary("serve-modes", &["pry", "--serve"], &input, &[]);
    assert_eq!(code, 0);
    assert_eq!(
        lines[2]["result"],
        json!("undefined"),
        "the server's own session doesn't see it: {}",
        lines[2]
    );
    assert_eq!(lines[3]["result"], json!("read-only"), "{}", lines[3]);
}

#[test]
fn dry_runs_roll_back_every_connection_inside_a_transaction() {
    // With `reporting` in a file of its own, a pooled connection outside the session's
    // transaction would keep what it wrote...
    let reporting = std::env::temp_dir().join(format!("prybox-reporting-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&reporting);
    let url = sqlite_url(&reporting);
    let input = [
        r#"{"id": 1, "code": "await db.connection(\"reporting\").execute(\"create table events (id integer primary key autoincrement, name text not null, created_at text not null, updated_at text not null)\"); 1"}"#,
        r#"{"id": 2, "mode": "dry-run", "code": "await db.transaction(async () => { await Event.create({ name: \"model\" }); await db.connection(\"reporting\").transaction(async () => { await db.connection(\"reporting\").events.insert({ name: \"nested\" }) }) }); await Event.count()"}"#,
        r#"{"id": 3, "mode": "read-only", "code": "await db.transaction(async () => await db.connection(\"reporting\").scalar(\"pragma query_only\"))"}"#,
        r#"{"id": 4, "code": "await Event.count()"}"#,
    ]
    .join("\n");
    let (lines, code) = run_binary(
        "serve-connections",
        &["pry", "--serve", "--write"],
        &input,
        &[("REPORTING_DATABASE_URL", &url)],
    );
    let _ = std::fs::remove_file(&reporting);
    assert_eq!(code, 0);
    assert_eq!(lines[2]["result"], json!(2), "the dry run sees its writes: {lines:#?}");
    assert_eq!(
        lines[3]["result"],
        json!(1),
        "read-only holds inside db.transaction: {lines:#?}"
    );
    assert_eq!(lines[4]["result"], json!(0), "and both rolled back: {lines:#?}");
}

#[test]
fn serve_drops_what_a_timed_out_request_left_running() {
    // The first request times out mid-script; its insert must never run, not even while a later
    // request drives the runtime...
    let input = [
        r#"{"id": 1, "timeout": 0.1, "code": "await sleep(300); await db.users.insert({ name: \"Ghost\", email: \"g@example.com\", password: \"x\" }); 1"}"#,
        r#"{"id": 2, "code": "await sleep(600); 2"}"#,
        r#"{"id": 3, "code": "await db.users.where(\"name\", \"Ghost\").count()"}"#,
    ]
    .join("\n");
    let (lines, code) = run_binary("serve-leftovers", &["pry", "--serve", "--write"], &input, &[]);
    assert_eq!(code, 0);
    assert_eq!(lines[1]["error"]["name"], json!("TimeoutError"), "{lines:#?}");
    assert_eq!(lines[2]["result"], json!(2));
    assert_eq!(
        lines[3]["result"],
        json!(0),
        "the timed-out request's insert never ran: {lines:#?}"
    );
}

#[test]
fn serve_answers_every_request_after_a_failed_reset() {
    // The include fails once a user exists, so the reset after the insert fails...
    let include = std::env::temp_dir().join(format!("prybox-reset-{}.js", std::process::id()));
    std::fs::write(
        &include,
        r#"if (await db.users.count() > 0) throw new Error("not empty")"#,
    )
    .unwrap();
    let input = [
        r#"{"id": 1, "code": "await User.create({ name: \"x\", email: \"x@example.com\", password: \"x\" }); 1"}"#,
        r#"{"id": 2, "op": "reset"}"#,
        r#"{"id": 3, "op": "describe"}"#,
        r#"{"id": 4, "code": "1"}"#,
        r#"{"id": 5, "op": "ping"}"#,
    ]
    .join("\n");
    let (lines, code) = run_binary(
        "serve-reset",
        &["pry", "--serve", "--write", "-i", include.to_str().unwrap()],
        &input,
        &[],
    );
    let _ = std::fs::remove_file(&include);
    assert_eq!(code, 0);
    let ids: Vec<Json> = lines[1..].iter().map(|line| line["id"].clone()).collect();
    assert_eq!(
        ids,
        [json!(1), json!(2), json!(3), json!(4), json!(5)],
        "one answer per request: {lines:#?}"
    );
    assert_eq!(
        (lines[2]["ok"].clone(), lines[3]["ok"].clone(), lines[4]["ok"].clone()),
        (json!(false), json!(false), json!(false))
    );
    assert_eq!(lines[5]["result"], json!("pong"));
}

#[test]
fn serve_refuses_timeouts_it_cant_wait_and_keeps_include_logs_out() {
    let include = std::env::temp_dir().join(format!("prybox-logs-{}.js", std::process::id()));
    std::fs::write(&include, r#"console.log("from the include")"#).unwrap();
    let input = [
        r#"{"id": 1, "code": "1", "timeout": 1e308}"#,
        r#"{"id": 2, "code": "2", "mode": "read-only"}"#,
        r#"{"id": 3, "code": "3", "timeout": 1e19}"#,
    ]
    .join("\n");
    let (lines, code) = run_binary(
        "serve-timeouts",
        &["pry", "--serve", "--write", "-i", include.to_str().unwrap()],
        &input,
        &[],
    );
    let _ = std::fs::remove_file(&include);
    assert_eq!(code, 0);
    assert_eq!(lines[1]["error"]["name"], json!("ProtocolError"), "{lines:#?}");
    assert_eq!(
        (lines[2]["result"].clone(), lines[2]["logs"].clone()),
        (json!(2), json!([])),
        "{lines:#?}"
    );
    assert_eq!(
        lines[3]["error"]["name"],
        json!("ProtocolError"),
        "a timeout past what the clock holds: {lines:#?}"
    );
    let (lines, code) = run_binary(
        "timeout-nan",
        &["pry", "--json", "--timeout", "NaN", "-e", "1"],
        "",
        &[],
    );
    assert_eq!((code, lines[0]["phase"].clone()), (1, json!("setup")), "{lines:#?}");
}

#[test]
fn machine_output_reports_setup_failures_on_stdout() {
    let (lines, code) = run_binary(
        "serve-missing",
        &["pry", "--serve", "-i", "/nonexistent/prybox.js"],
        "",
        &[],
    );
    assert_eq!(code, 1);
    assert_eq!(
        (lines[0]["ready"].clone(), lines[0]["v"].clone()),
        (json!(false), json!(1)),
        "{lines:?}"
    );
    let (lines, code) = run_binary(
        "describe-missing",
        &["pry", "--describe", "-i", "/nonexistent/prybox.js"],
        "",
        &[],
    );
    assert_eq!(code, 1);
    assert_eq!(
        (lines[0]["ok"].clone(), lines[0]["phase"].clone()),
        (json!(false), json!("setup")),
        "{lines:?}"
    );

    // A timeout in an included file is still a timeout...
    let busy = std::env::temp_dir().join(format!("prybox-busy-{}.js", std::process::id()));
    std::fs::write(&busy, "while (true) {}").unwrap();
    let (lines, code) = run_binary(
        "include-timeout",
        &[
            "pry",
            "--json",
            "-e",
            "1",
            "--timeout",
            "0.1",
            "-i",
            busy.to_str().unwrap(),
        ],
        "",
        &[],
    );
    let _ = std::fs::remove_file(&busy);
    assert_eq!(
        (code, lines[0]["error"]["name"].clone()),
        (124, json!("TimeoutError")),
        "{lines:?}"
    );
}

// -------------------------------------------------------------------------------------------------
// describe(), and one shape for what scripts read
// -------------------------------------------------------------------------------------------------

#[laravel::test(app = app::testing::create)]
async fn describe_shows_the_whole_app_in_one_call(app: Application) {
    let described = eval(&app, "await prybox.describe()").await;
    for key in [
        "v",
        "prybox",
        "app",
        "mode",
        "connections",
        "tables",
        "models",
        "functions",
        "jobs",
        "events",
        "notifications",
        "routes",
        "config",
        "api",
    ] {
        assert!(described.get(key).is_some(), "describe() has {key}");
    }
    assert!(described["tables"].as_array().unwrap().contains(&json!("books")));
    let user = described["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["name"] == "User")
        .unwrap();
    assert!(user["relations"].as_array().unwrap().contains(&json!("books")));
    let wrote = user["methods"]
        .as_array()
        .unwrap()
        .iter()
        .find(|method| method["name"] == "wrote")
        .unwrap();
    assert_eq!(
        wrote["params"],
        json!([{ "name": "book", "type": "Book" }]),
        "parameters as objects, types without module paths"
    );
    let greet = described["functions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|function| function["name"] == "greet")
        .unwrap();
    assert_eq!(
        (greet["readOnly"].clone(), greet["params"].clone()),
        (json!(true), json!([{ "name": "user", "type": "Option<User>" }]))
    );
    assert!(
        described["events"]
            .as_array()
            .unwrap()
            .contains(&json!("BookPublished"))
    );
    assert!(
        described["routes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|route| route["uri"] == "/api/books")
    );

    // ...and the same from the command line, whole, with no list cut short.
    let (code, stdout, _) = pry(&app, &["--describe"]).await;
    assert_eq!(code, 0);
    let report: Json = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(report["result"]["models"], described["models"]);
    assert!(report.get("truncated").is_none());
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn scripts_read_one_consistent_shape(app: Application) {
    seed(&app).await;
    let script = r#"[
        (await db.columns("books")).find(c => c.name === "id").autoIncrement,
        (await db.books.where("id", 1).where("title", "Dune").toSql()).bindings,
        (await Book.where("title", "Dune").first()).created_at === (await db.books.where("title", "Dune").first()).created_at,
        (await Book.first()).created_at.endsWith("Z"),
    ]"#;
    assert_eq!(
        eval(&app, script).await,
        json!([true, [1, "Dune"], true, true]),
        "camelCase keys, plain bindings, one date format"
    );
    let parsed = eval(&app, r#"JSON.parse('{"__proto__": {"x": 1}, "a": 2}')"#).await;
    assert_eq!(
        parsed,
        json!({ "__proto__": { "x": 1 }, "a": 2 }),
        "every key survives, `__proto__` too"
    );
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn discover_leaves_out_what_the_build_cant_reach(app: Application) {
    let user = eval(&app, r#"(await prybox.describe()).models.find(m => m.name === "User")"#).await;
    let scopes = user["scopes"].as_array().unwrap();
    assert!(
        scopes.contains(&json!("admins"))
            && !scopes
                .iter()
                .any(|scope| scope.as_str().unwrap().starts_with("testing")),
        "a cfg(test) scope: {user}"
    );
    assert_eq!(
        eval(&app, r#"await Catalog.tally(["a", "b"], "x")"#).await,
        json!(3),
        "parameters named like the glue's variables"
    );
    // An app type named `Value` builds, and fails only when a script passes one...
    seed(&app).await;
    let (code, report) = pry_json(&app, "await Catalog.rank(await Book.first(), 1)", &[]).await;
    assert_eq!(code, 1, "{report}");
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .contains("doesn't implement serde's `Deserialize`"),
        "{report}"
    );
    // A parameter type named like a model, `dto::Book`, goes through serde, and its `impl` isn't
    // the model's; one taking the app mutably is left out, as are test-only methods and factories...
    assert_eq!(
        eval(&app, r#"await Catalog.preview({ title: "Dune" })"#).await,
        json!("Preview: DUNE")
    );
    let book = eval(
        &app,
        r#"(await prybox.describe()).models.find(m => m.name === "Book").methods.map(m => m.name)"#,
    )
    .await;
    assert!(!book.as_array().unwrap().contains(&json!("shouted")), "{book}");
    let event = eval(
        &app,
        r#"(await prybox.describe()).models.find(m => m.name === "Event").factory"#,
    )
    .await;
    assert_eq!(event, Json::Null, "a cfg(test) factory");
    assert_eq!(eval(&app, "typeof Library.testOnly").await, json!("undefined"));
    // A model method may take `Self`: another record, or its key...
    let same = r#"const [a, b] = await User.orderBy("id").limit(2).get(); [await a.sameAs(a), await a.sameAs(b.id)]"#;
    assert_eq!(eval(&app, same).await, json!([true, false]));
    // ...and a model's pluck gives the model's values, booleans as booleans on SQLite too.
    assert_eq!(
        eval(
            &app,
            r#"(await User.pluck("is_admin")).every(value => typeof value === "boolean")"#
        )
        .await,
        json!(true)
    );
    // ...and so does an async method whose future isn't `Send`.
    let (code, report) = pry_json(&app, "await Catalog.localCount()", &[]).await;
    assert_eq!(code, 1, "{report}");
    assert!(
        report["error"]["message"].as_str().unwrap().contains("isn't `Send`"),
        "{report}"
    );
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn tables_live_on_db_and_models_are_the_only_capitalized_globals(app: Application) {
    seed(&app).await;
    let script = format!(
        r#"{CREATE_EVENTS};
        await db.connection("reporting").events.insert({{ name: "signup" }});
        [
            typeof Books, typeof Users, typeof User,
            await db.books.count(), await db.table("books").count(),
            String(db.users), await db.connection("reporting").events.count(),
            typeof db.query, Object.keys(db).includes("books"),
        ]"#
    );
    assert_eq!(
        eval(&app, &script).await,
        json!([
            "undefined",
            "undefined",
            "object",
            3,
            3,
            "[Query users] (await .get(), .first(), .count(), ...)",
            1,
            "function",
            true
        ]),
        "db.books is the raw table, User the model; db's own methods keep their names"
    );
    close_databases().await;
}

// -------------------------------------------------------------------------------------------------
// Bindings: the final review's reproductions
// -------------------------------------------------------------------------------------------------

#[laravel::test(app = app::testing::create)]
async fn an_empty_where_still_needs_a_where(app: Application) {
    seed(&app).await;
    for script in [
        "const filters = {}; await db.books.where(filters).delete()",
        "await db.books.where(q => q).update({ pages: 2 })",
        "await Book.where({}).delete()",
    ] {
        let (code, report) = pry_json(&app, script, &[]).await;
        assert_eq!(code, 1, "{script}: {report}");
        assert!(
            report["error"]["message"].as_str().unwrap().contains("without a where"),
            "{script}: {report}"
        );
    }
    assert_eq!(eval(&app, "await db.books.count()").await, json!(3));
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn raw_table_writes_stay_on_their_connection(app: Application) {
    seed(&app).await;
    let script = format!(
        r#"{CREATE_EVENTS};
        const reporting = db.connection("reporting");
        const created = await reporting.events.create({{ name: "signup" }});
        let error = null;
        try {{ await reporting.events.insert([{{ name: "kept?" }}, {{ id: created.id, name: "duplicate" }}]); }} catch (e) {{ error = e.name; }}
        [created.name, error, await reporting.events.pluck("name")]"#
    );
    assert_eq!(
        eval(&app, &script).await,
        json!(["signup", "Error", ["signup"]]),
        "the failed insert rolled back on its own connection"
    );
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn aggregates_read_the_rows_a_query_returns(app: Application) {
    seed(&app).await;
    let script = r#"[
        await db.books.orderBy("pages", "desc").limit(2).sum("pages"),
        await db.books.limit(2).orderBy("id").max("pages"),
        await db.books.latest().sum("pages"),
        await db.books.where("pages", ">", 10000).sum("pages"),
        await db.books.where("pages", ">", 10000).max("pages"),
        await Book.orderBy("pages").limit(1).sum("pages"),
        await db.books.select("id").pluck("title"),
        await db.books.orderByRaw("pages desc").pluck("title"),
        await db.books.orderByRaw("pages DESC, title ASC").pluck("title"),
        await db.books.join("users", "users.id", "=", "books.user_id").select("books.id", "users.name").orderBy("books.id").pluck("users.name"),
        await db.books.selectRaw("title").orderBy("id").pluck("pages"),
        (await db.books.selectRaw("user_id, count(*) as n").groupBy("user_id").orderBy("n", "desc").get()).map(r => r.n),
    ]"#;
    assert_eq!(
        eval(&app, script).await,
        json!([
            1142,
            412,
            1442,
            0,
            null,
            300,
            ["Dune", "Emma", "Ulysses"],
            ["Ulysses", "Dune", "Emma"],
            ["Ulysses", "Dune", "Emma"],
            ["Sam", "Sam", "Mia"],
            [412, 300, 730],
            [2, 1]
        ])
    );
    let (code, report) = pry_json(&app, r#"await db.books.groupBy("user_id").sum("pages")"#, &[]).await;
    assert_eq!(code, 1, "{report}");
    assert!(
        report["error"]["message"].as_str().unwrap().contains("grouped"),
        "{report}"
    );
    let (code, report) = pry_json(
        &app,
        r#"await db.books.groupBy("user_id").having(db.count("nope"), ">", 0).get()"#,
        &[],
    )
    .await;
    assert_eq!(code, 1, "{report}");
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .contains("has no column `nope`"),
        "{report}"
    );
    let joined = r#"const seen = []; await db.books.join("users as u", "u.id", "books.user_id").select("books.id", "u.name").chunkById(2, rows => { seen.push(rows.length); }); seen"#;
    assert_eq!(eval(&app, joined).await, json!([2, 1]));
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn sqlite_dates_compare_as_times(app: Application) {
    seed(&app).await;
    let script = r#"
        const book = await db.books.orderBy("id").first();
        const day = book.created_at.slice(0, 10);
        [
            await db.books.where("created_at", book.created_at).count(),
            await Book.where("created_at", book.created_at).count(),
            await db.books.whereBetween("created_at", [`${day} 00:00:00`, `${day} 23:59:59`]).count(),
            await db.books.where("created_at", ">=", `${day} 00:00:00`).count(),
            (await db.books.min("created_at")).endsWith("Z"),
        ]"#;
    assert_eq!(eval(&app, script).await, json!([1, 1, 3, 3, true]));
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn secret_columns_stay_secret_whatever_the_case(app: Application) {
    seed(&app).await;
    for script in [
        r#"await User.max("password")"#,
        r#"await User.min("PASSWORD")"#,
        r#"await User.pluck("password")"#,
        r#"await db.users.create({ name: "Plain", email: "plain@example.com", PASSWORD: "plaintext" })"#,
    ] {
        let (code, report) = pry_json(&app, script, &[]).await;
        assert_eq!(code, 1, "{script}: {report}");
        assert!(
            report["error"]["message"].as_str().unwrap().contains("secret"),
            "{script}: {report}"
        );
    }
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn create_handles_composite_keys_and_new_tables(app: Application) {
    seed(&app).await;
    let script = r#"
        await db.execute("create table book_tag (book_id integer not null, tag_id integer not null, primary key (book_id, tag_id))");
        await db.execute("create table notes (body text not null, stamp bigint)");
        [
            await db.table("book_tag").create({ book_id: 1, tag_id: 2 }),
            await db.table("book_tag").count(),
            await db.table("notes").create({ body: "hi" }),
        ]"#;
    assert_eq!(
        eval(&app, script).await,
        json!([{ "book_id": 1, "tag_id": 2 }, 1, { "body": "hi" }])
    );
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn bad_requests_and_arguments_are_type_errors(app: Application) {
    for script in [
        r#"await app.get("/api/books?q=hello world")"#,
        r#"await app.request("POST", "/api/books", { form: { a: { nested: 1 } } })"#,
        r#"await sleep("soon")"#,
    ] {
        let (code, report) = pry_json(&app, script, &[]).await;
        assert_eq!(code, 1, "{script}: {report}");
        assert_eq!(report["error"]["name"], json!("TypeError"), "{script}: {report}");
    }
    close_databases().await;
}

// -------------------------------------------------------------------------------------------------
// The engine and prelude: the final review's reproductions
// -------------------------------------------------------------------------------------------------

#[laravel::test(app = app::testing::create)]
async fn scripts_pass_values_as_javascript_means_them(app: Application) {
    seed(&app).await;
    let script = r#"
        const opts = {};
        const dune = BigInt((await db.books.where("title", "Dune").first()).id);
        await db.books.where("title", "Dune").update({ title: "Dune", isbn: opts.isbn });
        let typo = null;
        try { db.books.where("isbn", opts.isbm); } catch (e) { typo = e.name; }
        let limit = null;
        try { db.books.limit("abc"); } catch (e) { limit = e.name; }
        [
            (await db.books.where("title", "Dune").first()).isbn,
            typo,
            limit,
            (await db.books.where("id", dune).orderBy("id").get()).length,
            (await Book.find(dune)).title,
            ["Dune 😀".slice(0, 6), 1],
            await db.transaction(async (tx) => await tx.books.count()),
            String(db.books.whereRaw("pages > 300").orderByRaw("pages desc")),
            String(User.whereIn("id", [1, 2]).with("books")),
        ]"#;
    assert_eq!(
        eval(&app, script).await,
        json!([
            "978-0441013593",
            "TypeError",
            "TypeError",
            1,
            "Dune",
            ["Dune \u{fffd}", 1],
            3,
            "[Query books where pages > 300 order by pages desc] (await .get(), .first(), .count(), ...)",
            "[Model User where id in [1,2] with books] (await .get(), .first(), .count(), ...)",
        ])
    );

    let (code, report) = pry_json(
        &app,
        r#"queueMicrotask(() => { throw new Error("real message") }); await sleep(10)"#,
        &[],
    )
    .await;
    assert_eq!(code, 1, "{report}");
    assert_eq!(report["error"]["message"], json!("real message"), "{report}");

    let (code, report) = pry_json(
        &app,
        r#"console.table(await User.orderBy("id").first(), ["name"])"#,
        &[],
    )
    .await;
    assert_eq!(code, 0, "{report}");
    assert!(
        report["logs"].to_string().contains("Sam"),
        "one object is one row: {report}"
    );
    close_databases().await;
}

#[test]
fn an_endless_promise_chain_still_times_out() {
    // The real binary, whose runtime the chain could starve where the test's didn't...
    for prefix in ["", "(() => {})();", "(() => {})(); (() => {})(); (() => {})();"] {
        let script = format!("{prefix} const f = () => Promise.resolve().then(f); f(); 42");
        let (lines, code) = run_binary("chain", &["pry", "-e", &script, "--json", "--timeout", "0.5"], "", &[]);
        assert_eq!(code, 0, "{lines:#?}");
        assert_eq!(lines[0]["result"], json!(42), "{lines:#?}");
    }
    let (lines, code) = run_binary(
        "chain-throw",
        &[
            "pry",
            "-e",
            "const f = () => { Promise.resolve().then(f) }; f(); throw new Error(\"boom\")",
            "--json",
            "--timeout",
            "0.5",
        ],
        "",
        &[],
    );
    assert_eq!(code, 1, "{lines:#?}");
    assert_eq!(
        lines[0]["error"]["message"],
        json!("boom"),
        "the script's own error, not the timeout: {lines:#?}"
    );
}

#[laravel::test(app = app::testing::create)]
async fn a_dry_run_schema_change_is_rolled_back_with_its_tables(app: Application) {
    seed(&app).await;
    let session = Session::start(
        &app,
        SessionOptions {
            mode: Mode::DryRun,
            ..SessionOptions::default()
        },
    )
    .await
    .unwrap();
    // MySQL and MariaDB commit before DDL, so a dry run refuses it there...
    let driver = session.eval("await db.driver()").await.result.unwrap().to_json();
    if !driver
        .as_str()
        .is_some_and(|driver| driver.starts_with("MySQL") || driver.starts_with("MariaDB"))
    {
        let renamed = session
            .eval(r#"await db.execute("alter table books rename to books_old"); await db.table("books_old").count()"#)
            .await;
        assert_eq!(
            renamed.result.unwrap(),
            Output::Value(json!(3)),
            "the rest of the script sees the change"
        );
        let count = session.eval("await db.books.count()").await;
        assert_eq!(
            count.result.unwrap(),
            Output::Value(json!(3)),
            "the next input sees the rolled-back schema"
        );
    }

    let session = Session::start(&app, SessionOptions::default()).await.unwrap();
    session
        .eval(r#"await db.execute("create table notes (id integer primary key, body text)")"#)
        .await
        .result
        .unwrap();
    let proxied = session.eval(r#"await db.notes.count()"#).await;
    assert_eq!(
        proxied.result.unwrap(),
        Output::Value(json!(0)),
        "a new table gets its db.<table>"
    );
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn a_result_stands_when_only_unawaited_work_is_cut_short(app: Application) {
    for script in [
        r#"await Promise.race([db.scalar("select 42"), sleep(5000).then(() => { throw new Error("late") })])"#,
        "const f = () => Promise.resolve().then(f); f(); 42",
    ] {
        let (code, report) = pry_json(&app, script, &["--timeout", "0.5"]).await;
        assert_eq!(code, 0, "{script}: {report}");
        assert_eq!(report["result"], json!(42), "{script}: {report}");
        assert!(
            report["logs"]
                .to_string()
                .contains("didn't await was stopped by the timeout"),
            "{script}: {report}"
        );
    }
    close_databases().await;
}

#[laravel::test(app = app::testing::create)]
async fn sqlite_dates_compare_as_times_in_a_table_read_while_empty(app: Application) {
    let session = Session::start(&app, SessionOptions::default()).await.unwrap();
    session.eval("await db.books.count()").await.result.unwrap();
    session
        .eval(r#"const u = await User.create({ name: "T", email: "t@example.com", password: "secret" }); await Book.create({ user_id: u.id, title: "Dune", pages: 1 })"#)
        .await
        .result
        .unwrap();
    let script = r#"
        const book = await db.books.first();
        const day = book.created_at.slice(0, 10);
        [
            await db.books.where("created_at", book.created_at).count(),
            await db.books.whereBetween("created_at", [`${day} 00:00:00`, `${day} 23:59:59`]).count(),
        ]"#;
    let result = session.eval(script).await.result.unwrap();
    // The exact match holds on every driver; the day's range needs the stored format on SQLite...
    assert_eq!(result, Output::Value(json!([1, 1])));
    close_databases().await;
}
