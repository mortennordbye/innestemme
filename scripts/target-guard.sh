#!/usr/bin/env bash
# Keeps each Cargo build profile in target/ under a size. Cargo never deletes old artifacts, so an
# active checkout grew to 14 GB of dev build (13 Dec 2026), and devclean leaves an active project's
# build alone. Only build output goes: the data in target/ (recordings, testset, corpus, replay,
# logs) stays, which a plain cargo clean would delete.
#   target-guard.sh            limit TARGET_LIMIT_GB per profile, default 8
set -euo pipefail
cd "$(dirname "$0")/.."
limit_kb=$(( ${TARGET_LIMIT_GB:-8} * 1024 * 1024 ))
for profile in dev release; do
  dir=target/$([ "$profile" = dev ] && echo debug || echo "$profile")
  [ -d "$dir" ] || continue
  kb=$(du -sk "$dir" | cut -f1)
  if [ "$kb" -gt "$limit_kb" ]; then
    echo "target-guard: $dir is $(( kb / 1024 / 1024 )) GB, over ${TARGET_LIMIT_GB:-8} GB: removing it (build output only)"
    cargo clean --profile "$profile"
  fi
done
