#!/usr/bin/env bash
# Reads commit headers (first lines) from stdin, one per line, and fails unless
# each is a short Conventional Commit header, for example `fix: handle stream
# disconnects`. PR titles use the same rule because squash merges turn them
# into the commit on main that release-please reads.
set -euo pipefail

max_length=72
types='build|chore|ci|docs|feat|fix|perf|refactor|revert|style|test'
pattern="^(${types})(\([[:alnum:]._/-]+\))?!?: [^[:space:]](.*[^.[:space:]])?$"

failed=0
while IFS= read -r header || [[ -n $header ]]; do
  if [[ ! $header =~ $pattern ]]; then
    echo "::error::Not a Conventional Commit header: \"$header\". Use \`<type>[(scope)][!]: <description>\` with one of: ${types//|/, }, and no trailing period."
    failed=1
  elif (( ${#header} > max_length )); then
    echo "::error::Header is ${#header} characters; keep it to ${max_length} or fewer: \"$header\""
    failed=1
  else
    echo "ok: $header"
  fi
done
exit "$failed"
