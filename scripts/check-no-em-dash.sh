#!/usr/bin/env bash
# Docs style gate: no em dashes (U+2014) in the docs site or repo Markdown.
# Use commas, colons, parentheses or separate sentences instead.
#
#   scripts/check-no-em-dash.sh            # every tracked *.md / *.mdx
#   scripts/check-no-em-dash.sh FILE...    # only these files (paths from where you are)
#
# Excluded: historical or mirrored text we do not rewrite (CHANGELOGs, release
# notes and backfill, blog posts, dated changelog entries). Generated reference pages are covered: their generators
# pass output through scripts/docs-generators/prose-style.ts.
set -euo pipefail

root=$(cd "$(git rev-parse --show-toplevel)" && pwd -P)

EXCLUDE='(^|/)CHANGELOG[^/]*\.md$|^\.github/release-backfill/|^\.github/release-notes/|^blog/|^docs/changelog/'
EM=$'\xe2\x80\x94'

# FILE arguments are resolved here, before the cd: a path that names no file
# would otherwise pass without being read.
files=()
add() {
  [[ "$1" =~ \.(md|mdx)$ ]] && [[ ! "$1" =~ $EXCLUDE ]] || return 0
  files+=("$1")
}
if [ "$#" -gt 0 ]; then
  for file in "$@"; do
    [ -f "$file" ] || { echo "no such file: $file" >&2; exit 2; }
    dir=$(cd -- "$(dirname -- "$file")" && pwd -P)
    path="$dir/$(basename -- "$file")"
    add "${path#"$root/"}"
  done
  cd "$root"
else
  cd "$root"
  while IFS= read -r -d '' file; do
    # Deleted in the working tree but still tracked: nothing to read.
    if [ -f "$file" ]; then add "$file"; fi
  done < <(git ls-files -z -- '*.md' '*.mdx')
fi

[ "${#files[@]}" -eq 0 ] && { echo "No Markdown files to check."; exit 0; }

# grep exits 1 for "no match" and 2 when a file could not be read; xargs folds
# both into one code, so unreadable files are found first.
for file in "${files[@]}"; do
  [ -r "$file" ] || { echo "cannot read $file" >&2; exit 2; }
done
hits=$(printf '%s\0' "${files[@]}" | LC_ALL=C xargs -0 grep -aHn -e "$EM" -- || true)
if [ -n "$hits" ]; then
  echo "Em dashes found. Rewrite with commas, colons, parentheses or separate sentences:"
  echo
  echo "$hits"
  echo
  echo "$(printf '%s\n' "$hits" | wc -l | tr -d ' ') line(s) in $(printf '%s\n' "$hits" | cut -d: -f1 | sort -u | wc -l | tr -d ' ') file(s)."
  exit 1
fi
echo "No em dashes in ${#files[@]} Markdown files."
