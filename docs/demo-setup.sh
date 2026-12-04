# Sets up the demo recordings (docs/demo.tape, docs/demo-social.tape): a new SQLite database with
# sample data in a temporary folder, and the demo app's environment, with a HOME of its own so a
# recording doesn't touch your shell or prybox history. The tapes source it from the repository's
# root; build the demo app first with `cargo build -p demo-app`.

prybox_demo_app="$PWD/target/debug/demo-app"
if [ ! -x "$prybox_demo_app" ]; then
  echo "build the demo app first: cargo build -p demo-app" >&2
  return 1
fi

# Earlier recordings' databases go first.
rm -rf "${TMPDIR:-/tmp}"/prybox-demo.*
prybox_demo_dir=$(mktemp -d "${TMPDIR:-/tmp}/prybox-demo.XXXXXX")
mkdir -p "$prybox_demo_dir/home"
export APP_ENV=local APP_NAME=bookshop APP_DEBUG=true
export DB_CONNECTION=sqlite DATABASE_URL="sqlite://$prybox_demo_dir/bookshop.sqlite?mode=rwc"
export REPORTING_DATABASE_URL="sqlite::memory:" ARCHIVE_DATABASE_URL="sqlite::memory:"
export CACHE_STORE=database QUEUE_CONNECTION=database SESSION_DRIVER=memory MAIL_MAILER=log
export OTEL_SDK_DISABLED=true HOME="$prybox_demo_dir/home"

(
  cd examples/demo-app &&
    "$prybox_demo_app" migrate >/dev/null 2>&1 &&
    "$prybox_demo_app" pry -e '
      const sam = await User.factory().create({ name: "Sam Carter", email: "sam@example.com" });
      const mia = await User.factory().create({ name: "Mia Lopez", email: "mia@example.com" });
      await Book.insert([
        { user_id: sam.id, title: "Dune", pages: 412 },
        { user_id: sam.id, title: "Emma", pages: 300 },
        { user_id: mia.id, title: "Ulysses", pages: 730 },
        { user_id: mia.id, title: "Middlemarch", pages: 880 },
        { user_id: sam.id, title: "Persuasion", pages: 249 },
      ]);
    ' >/dev/null
)
