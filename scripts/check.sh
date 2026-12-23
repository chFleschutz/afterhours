#!/usr/bin/env bash
# The one check command: run it before every commit. CI runs the same script.
set -euo pipefail
cd "$(dirname "$0")/.."

cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test   # also regenerates web/src/lib/types

if [ -n "${CI:-}" ] && [ -n "$(git status --porcelain -- web/src/lib/types)" ]; then
  echo "web/src/lib/types is out of date: run cargo test and commit the generated files." >&2
  git status --porcelain -- web/src/lib/types >&2
  exit 1
fi

cd web
npm run check
npm test
npm run build
