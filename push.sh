#!/bin/sh
# Publish wip-stack features to main without cutting a release.
# Thin wrapper for `release.sh --sync-only` so `git push` doesn't become muscle
# memory (a plain push from wip-stack leaks the ../slint patch via the
# 'Merge branch local-only' commit).
exec "$(dirname "$0")/release.sh" --sync-only "$@"
