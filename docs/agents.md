# Agents and scripts

prybox runs headless as well as interactively: a script, a cron job, or a coding agent can run JavaScript against the app and get one JSON object back.

Each run boots the app in its own process, against the app's real database, models, cache, and queue. It isn't attached to a running server, so a singleton's state starts fresh in every run, and nothing a server holds in memory is visible. To keep variables and connections across several scripts, use [`--serve`](#one-session-many-scripts---serve).

- [Running a script](#running-a-script)
- [The JSON envelope](#the-json-envelope)
- [Exit codes](#exit-codes)
- [Long results and large integers](#long-results-and-large-integers)
- [Discover the app: `--describe`](#discover-the-app---describe)
- [One session, many scripts: `--serve`](#one-session-many-scripts---serve)
- [The agent skill](#the-agent-skill)

## Running a script

```shell
cargo pry -e 'await db.users.count()' --json --read-only                   # development
./app pry -e 'await User.where("email", "taylor@example.com").first()' --json --read-only --timeout 10
echo 'await db.query("select count(*) as n from jobs")' | ./app pry --json --read-only
./app pry scripts/backfill.js --dry-run          # see what it would change, then roll it back
```

- **`-e CODE`** (or `--execute`) runs code.
- **A file**, `pry scripts/backfill.js`, runs that file.
- **stdin** runs whatever is piped in, when stdin isn't a terminal.
- **`-i FILE`** (or `--include`, repeatable) runs a file first, so its functions are ready.

The value of the last expression is the result. Without `--json`, it prints as it would in the REPL, with tables for rows. Pass `--read-only` unless the script should change data, and `--timeout` to bound it. See [Production](production.md) for what each mode guarantees.

## The JSON envelope

With `--json`, stdout gets exactly one JSON object, whether the script succeeds or fails, and prybox prints nothing else there. `v` is the envelope's version, which changes only when a field changes incompatibly; new fields don't change it.

```json
{"v":1,"ok":true,"result":{"id":1,"email":"taylor@example.com"},"logs":[],"mode":"read-only","durationMs":3}
{"v":1,"ok":false,"error":{"name":"ReadOnlyError","message":"updating `users` is not allowed in read-only mode","stack":null},"logs":[],"mode":"read-only","durationMs":1}
```

- **`ok`** says whether the script ran. On success there's a `result`, and on failure an `error` with `name`, `message`, and `stack`.
- **`logs`** holds what the script logged, as `{ "level", "message" }`, or `{ "level": "table", "rows", "columns" }` for `console.table`.
- **`mode`** is the mode the script ran in, and **`durationMs`** how long it took.
- **`warnings`** appears when prybox rolled back transactions the script left open.
- **`effects`** appears after a dry run that recorded email, notifications, text messages, broadcasts, or HTTP requests instead of sending them: `{ "mail": [..], "notifications": [..], "sms": [..], "broadcasts": [..], "http": [{ "method", "url" }] }`. Check it before running the script for real. See [What a dry run records](production.md#what-a-dry-run-records).
- **`truncated`** and **`hint`** appear when lists were cut. See [below](#long-results-and-large-integers).

A failure before the script runs, such as a file that can't be read, has `"phase": "setup"` and the error name `SetupError`:

```json
{"v":1,"ok":false,"phase":"setup","error":{"name":"SetupError","message":"can't read `nonexistent.js`: No such file or directory (os error 2)","stack":null},"logs":[]}
```

## Exit codes

| Exit code | Meaning |
| --- | --- |
| 0 | The script ran |
| 1 | The script threw, or prybox couldn't run it (including setup failures) |
| 2 | Nothing to run, or bad flags |
| 3 | Read-only or dry-run mode refused something the script did (`ReadOnlyError`, `DryRunError`) |
| 124 | `--timeout` cancelled the script (`TimeoutError`) |
| 130 | The script was cancelled, as by Ctrl+C |

## Long results and large integers

**Long results are cut.** With `--json`, each list in the result shows at most 200 items, and the report says what it cut, so a large table doesn't flood an agent's context:

```json
{"v":1,"ok":true,"result":[...],"truncated":[{"path":"result","total":48210,"shown":200}],"hint":"lists were cut to 200 items; narrow the query (where, limit, pluck, count), page with chunkById, or pass --max-rows","logs":[],"mode":"read-only","durationMs":41}
```

Narrow the query (`where`, `limit`, `pluck`, `count`), page through it with `chunkById`, or pass `--max-rows N` (0 shows everything). The cut applies to every list in the result, nested ones too, and `path` says which.

**Large integers stay exact.** JavaScript numbers hold integers exactly up to 2^53, so a 64-bit ID beyond that reaches scripts as a string of its digits, such as `"9007199254740993"`. It works anywhere an ID goes: `where`, `find`, a model argument, a job's field. Pass it back as it is. A field that takes text keeps such a string as text. Two limits: a job, event, or notification payload holding the same large ID both in a number field and in free-form JSON gets it as a number in both; and a large number inside a JSON column comes back as a string too, so writing that JSON back as it is stores the string. Convert it with `Number(..)` only where the value fits, or write such columns with SQL.

## Discover the app: `--describe`

`./app pry --describe` prints everything scripts can reach, as the `result` of one JSON envelope. `await prybox.describe()` returns the same from a script, and in the REPL, `/help` lists the same names. It includes:

- the app, its environment, and the session's mode;
- connections and tables;
- models, with their columns, relations, secret columns, scopes, methods, and factory states;
- functions and service methods, with typed parameters, doc comments, and whether they only read;
- jobs, events, notifications, routes, and config sections;
- a summary of the scripting API.

It's an agent's natural first call. `--describe` shows lists in full, without `--max-rows`.

## One session, many scripts: `--serve`

A tool or agent that runs several scripts in a row can keep one session open instead of starting a process per script. `pry --serve` reads one JSON request per line on stdin, and writes one response per line on stdout, in the `--json` shape plus the request's `id`. Variables, the schema, and database connections carry over, so only the first request pays for booting the app.

```shell
ssh prod 'cd /app && ./app pry --serve'          # read-only, as production starts
ssh prod 'cd /app && DATABASE_URL="$READONLY_DATABASE_URL" ./app pry --serve'   # and as a read-only database user
```

A tool that gives an agent production access should run prybox as [a read-only database user](production.md#a-read-only-database-user): then the database refuses writes too, not only prybox.

```text
← {"ready":true,"v":1,"prybox":"0.1.0","app":"shop","environment":"production","mode":"read-only"}
→ {"id":1,"code":"const ann = await User.where(\"email\", \"ann@example.com\").first()"}
← {"id":1,"v":1,"ok":true,"result":null,"logs":[],"mode":"read-only","durationMs":4}
→ {"id":2,"code":"await Order.where(\"user_id\", ann.id).count()","timeout":10}
← {"id":2,"v":1,"ok":true,"result":3,"logs":[],"mode":"read-only","durationMs":2}
```

- **The first line** says the server is ready, with the app, its environment, and the mode. If an `--include` file fails, or can't be read, it's `{"ready": false, "error": ..}` and the server stops with exit code 1.
- **A request** takes `code`, and optionally `id`, `timeout` (seconds), `maxRows`, and `mode`.
- **Other ops:** `{"op": "describe"}` is `prybox.describe()`. `{"op": "reset"}` starts a fresh session, without variables. `{"op": "ping"}` checks that the server is alive. `{"op": "quit"}`, or the end of stdin, stops it.
- **Bad requests** get a `ProtocolError`: a line that isn't JSON, an unknown field or op, or an eval without `code`.
- **The mode can only tighten.** A request's `mode` can make the session stricter for itself (`"read-only"`, `"dry-run"`), never looser. A server that started read-only, as production does, stays read-only whatever a client sends. Start it with `--write` to allow writes.
- **Each mode keeps its own session.** A request in a stricter mode than the server's runs in a session for that mode, started on first use. Its variables carry over to the next request in the same mode, not to the server's own. So a promise a read-only request leaves pending can only resume in a later read-only request.
- **One request at a time.** Each runs in its own transaction, as `-e` does, so nothing stays open on the database between requests.
- **Audit:** every script is recorded with the origin `serve`.

## The agent skill

`cargo prybox install` writes an agent skill, `.agents/skills/prybox/SKILL.md`, next to the skills Laravel for Rust apps already ship, and points `AGENTS.md` at it. Coding agents then know to query the app with `cargo pry -e '…' --json --read-only`, to start with `--describe`, and to leave production alone unless asked.

Running `cargo prybox install` again refreshes the skill for the installed version of prybox. To keep your own edits, delete the `prybox-skill` marker line at the top of the file, and the installer leaves it as it is.
