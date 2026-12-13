#!/usr/bin/env bash
# Keeps each Cargo build profile in target/ under a size. Cargo never deletes old artifacts, so an
# active checkout grew to 14 GB of dev build (13 Dec 2026), and devclean leaves an active project's
# build alone. Only build output goes: the data in target/ (recordings, testset, corpus, replay,
# logs) stays, which a plain cargo clean would delete.
#   target-guard.sh [dev|release ...]   default both; limit TARGET_LIMIT_GB per profile, whole GB, default 8
# make test and lint guard only dev: the release build is what make satellite and the replay and
# latency benches run, and a fat-LTO rebuild of it takes many minutes.
set -euo pipefail
cd "$(dirname "$0")/.."
limit_gb=${TARGET_LIMIT_GB:-8}
case $limit_gb in '' | *[!0-9]*) echo "target-guard: TARGET_LIMIT_GB must be whole GB, not '$limit_gb'" >&2; exit 2 ;; esac
# Base 10: a leading zero ("08") is octal to the shell.
limit_kb=$(( 10#$limit_gb * 1024 * 1024 ))
[ $# -gt 0 ] || set -- dev release
for profile in "$@"; do
  case $profile in
    dev) dir=target/debug ;;
    release) dir=target/release ;;
    *) echo "target-guard: unknown profile '$profile' (dev or release)" >&2; exit 2 ;;
  esac
  [ -d "$dir" ] || continue
  kb=$(du -sk "$dir" | cut -f1)
  if [ "$kb" -gt "$limit_kb" ]; then
    echo "target-guard: $dir is $(( kb / 1024 )) MB, over $limit_gb GB: removing it (build output only)"
    # The folder measured, whatever CARGO_TARGET_DIR says.
    cargo clean --profile "$profile" --target-dir target
  fi
done
