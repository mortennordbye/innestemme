#!/usr/bin/env bash
# The golden intent corpus: every text in target/corpus/heard.txt (fetch.sh) through the text rules of
# two builds, and the difference. Empty means the rules read every text the same way.
#   compare.sh [base ref, default origin/main] [other ref, default the working tree]
# A ref is checked out in a git worktree under target/corpus/ and gets this tree's
# examples/intent_corpus.rs, so a ref from before the tool still builds it. Each build has a target
# folder of its own: with one shared folder cargo took one tree's build as fresh for the other, and
# both sides ran the same binary.
set -euo pipefail
cd "$(dirname "$0")/../.."
ROOT=$PWD BASE=${1:-origin/main} OTHER=${2:-}
OUT=target/corpus
TOOL=crates/voice-assistant/examples/intent_corpus.rs
[ -s "$OUT/heard.txt" ] || { echo "no $OUT/heard.txt: run fetch.sh first"; exit 1; }

# The word filters (`shape:` lines) need crates/voice-assistant/src/shape.rs: a ref from before it
# builds the tool without them, and neither side's shape lines are compared.
SHAPES=1
for ref in "$BASE" ${OTHER:+"$OTHER"}; do
  if ! git cat-file -e "$ref:crates/voice-assistant/src/shape.rs" 2>/dev/null; then
    echo "note: $ref has no shape module, the word filters are not compared" >&2
    SHAPES=0
  fi
done

# Builds the tool in a tree and runs it on the corpus: build <tree> <name>.
build() {
  local tree=$1 name=$2
  if [ "$tree" != "$ROOT" ]; then cp "$TOOL" "$tree/$TOOL"; fi
  if [ "$SHAPES" = 0 ] && [ ! -f "$tree/crates/voice-assistant/src/shape.rs" ]; then
    sed -i.bak -e '/\/\/ shapes$/d' -e '/\/\/ shapes: from here/,/\/\/ shapes: end/d' "$tree/$TOOL"
    rm -f "$tree/$TOOL.bak"
  fi
  local dir="$ROOT/$OUT/$name-target"
  (cd "$tree" && CARGO_TARGET_DIR="$dir" cargo build -q -p voice-assistant --example intent_corpus)
  cp "$dir/debug/examples/intent_corpus" "$OUT/$name-intent_corpus"
  "$OUT/$name-intent_corpus" --catalogue "$OUT/heard.txt" | { if [ "$SHAPES" = 0 ]; then grep -v '^  shape: '; else cat; fi; } > "$OUT/$name.txt"
}

# Checks out a ref in target/corpus/<name>: checkout <ref> <name>.
checkout() {
  local ref=$1 dir=$OUT/$2
  if [ -d "$dir" ]; then
    git -C "$dir" checkout -q --force --detach "$ref"
  else
    git worktree add -q --detach "$dir" "$ref"
  fi
}

# Each build tree is 1.7 GB: gone once the outputs are written, unless KEEP_BUILDS=1 (quicker
# reruns while working on the rules). make clean-build removes kept ones.
[ "${KEEP_BUILDS:-}" = 1 ] || trap 'rm -rf "$OUT"/base-target "$OUT"/other-target' EXIT

checkout "$BASE" base
build "$ROOT/$OUT/base" base
if [ -n "$OTHER" ]; then
  checkout "$OTHER" other
  build "$ROOT/$OUT/other" other
else
  build "$ROOT" other
fi
if cmp -s "$OUT/base-intent_corpus" "$OUT/other-intent_corpus"; then
  echo "warning: both builds are the same binary" >&2
fi
texts=$(grep -vc '^  ' "$OUT/other.txt")
if diff -u "$OUT/base.txt" "$OUT/other.txt" > "$OUT/diff.txt"; then
  echo "same: $texts texts read alike by $BASE and ${OTHER:-the working tree}"
else
  echo "$(grep -c '^[-+]  ' "$OUT/diff.txt") lines differ in $texts texts; see $OUT/diff.txt"
  python3 -I scripts/corpus/shapes.py "$OUT/base.txt" "$OUT/other.txt"
  exit 1
fi
