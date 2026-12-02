#!/usr/bin/env bash
# The demo app's integration tests on SQLite, run a second time when the first run fails: see the
# note at the top of .github/workflows/ci.yml about laravel-rust's reused test databases.
set -uo pipefail

run() { cargo test -p demo-app --test prybox -- --test-threads=8; }

if run; then
  exit 0
fi
echo "::warning::The SQLite integration tests failed once; running them again (laravel-rust's refresh_database race)."
run
