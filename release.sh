#!/bin/sh
# Release / sync workflow for the wip-stack + local-only development style.
#
# Layout:
#   main       — the public branch, uses crates.io Slint. Pushed to origin.
#   local-only — a private branch holding the "WIP DO NOT PUSH: use local slint
#                checkout" commit (Cargo.toml `[patch.crates-io]` block).
#                Never pushed.
#   wip-stack  — integration branch = main + merge('local-only') + feature
#                commits. Where daily work happens. Pushed to origin but the
#                local-only content is stripped before it lands on main.
#
# Default behaviour (release):
#   1. Fast-forward local main to origin/main.
#   2. Cherry-pick feature commits from wip-stack onto main (non-merges,
#      excluding anything that lives on local-only), so the "Merge branch
#      'local-only'" commit and the ../slint patch never touch main.
#   3. Bump versionName (Cargo.toml) + versionCode (app/build.gradle),
#      refresh Cargo.lock, commit "$NEW_VERSION", tag v$NEW_VERSION.
#   4. Push main and the tag.
#   5. Reset wip-stack to main, then merge local-only back in so daily work
#      picks up the patched Slint again.
#   6. Build the signed AAB from wip-stack — the ../slint patch is in the
#      crate graph, so the shipping build has the tabwidget-focus fix and any
#      other pre-crates.io Slint changes.
#
# With --sync-only, steps 3, 4 (tag), and 6 are skipped: main is caught up on
# features and pushed, wip-stack is rebuilt on top, no version bump / AAB.
#
# Usage:
#   ./release.sh                # patch bump: 1.0.9 -> 1.0.10
#   ./release.sh 1.1.0          # explicit versionName
#   ./release.sh --sync-only    # publish features, don't cut a version
set -e
cd "$(dirname "$0")"

SYNC_ONLY=0
NEW_VERSION_ARG=""
for arg in "$@"; do
    case "$arg" in
        --sync-only) SYNC_ONLY=1 ;;
        -*) echo "release.sh: unknown flag '$arg'" >&2; exit 1 ;;
        *)
            if [ -n "$NEW_VERSION_ARG" ]; then
                echo "release.sh: unexpected extra argument '$arg'" >&2
                exit 1
            fi
            NEW_VERSION_ARG="$arg"
            ;;
    esac
done

BRANCH=$(git symbolic-ref --short HEAD 2>/dev/null || echo "")
if [ "$BRANCH" != "wip-stack" ]; then
    echo "release.sh: run from wip-stack (currently '$BRANCH')" >&2
    exit 1
fi

# Uncommitted work would either be lost by the reset below or accidentally
# swept into the version bump commit — both bad. Stash it out of the way and
# put it back once we finish successfully. Only pop on success: if the script
# aborts (e.g. a cherry-pick conflict), leaving the stash makes the situation
# obvious to `git stash list` and lets the user pop it manually after cleanup.
DIRTY=0
if ! git diff --quiet || ! git diff --cached --quiet; then
    git stash push -m "release.sh auto-stash"
    DIRTY=1
fi

# The `--not local-only` filter below is what keeps the ../slint patch off
# main. Without the branch we'd silently publish it.
git rev-parse --verify --quiet local-only >/dev/null || {
    echo "release.sh: 'local-only' branch missing — refusing to publish without the filter" >&2
    exit 1
}

git fetch origin main --tags

# Feature commits to publish: everything on wip-stack that isn't on main or on
# local-only, non-merges only (drops the "Merge branch 'local-only'" commit
# itself). --reverse so cherry-pick applies them oldest-first.
FEATURES=$(git rev-list --reverse --no-merges origin/main..HEAD --not local-only)

# Fast-forward local main to origin/main, then cherry-pick features (if any).
git branch -f main origin/main
git checkout main
if [ -n "$FEATURES" ]; then
    git cherry-pick $FEATURES
fi

if [ "$SYNC_ONLY" = "0" ]; then
    CURRENT_VERSION=$(sed -n 's/^version = "\([^"]*\)".*/\1/p' Cargo.toml | head -1)
    [ -n "$CURRENT_VERSION" ] || { echo "release.sh: no version in Cargo.toml" >&2; exit 1; }
    if [ -n "$NEW_VERSION_ARG" ]; then
        NEW_VERSION="$NEW_VERSION_ARG"
    else
        NEW_VERSION=$(echo "$CURRENT_VERSION" | awk -F. '{printf "%d.%d.%d", $1, $2, $3+1}')
    fi
    sed -i "s/^version = \"$CURRENT_VERSION\"/version = \"$NEW_VERSION\"/" Cargo.toml

    CURRENT_VC=$(sed -n 's/.*versionCode = \([0-9][0-9]*\).*/\1/p' app/build.gradle)
    [ -n "$CURRENT_VC" ] || { echo "release.sh: no versionCode in app/build.gradle" >&2; exit 1; }
    NEW_VC=$((CURRENT_VC + 1))
    sed -i "s/versionCode = $CURRENT_VC/versionCode = $NEW_VC/" app/build.gradle

    # Refresh Cargo.lock so the version-bump commit is build-consistent. No
    # actual build — resolving the graph is enough, and it's fast. On main
    # this uses crates.io Slint (the ../slint patch lives on local-only only).
    cargo metadata --format-version 1 >/dev/null

    git add Cargo.toml Cargo.lock app/build.gradle
    git commit -m "$NEW_VERSION"
    git tag -a "v$NEW_VERSION" -m "$NEW_VERSION"
fi

git push origin main
if [ "$SYNC_ONLY" = "0" ]; then
    git push origin "v$NEW_VERSION"
fi

# Rebuild wip-stack on new main. Reset (safe: working tree was clean and all
# committed features are now in main) then re-merge local-only so daily work
# picks up the ../slint patch again.
git checkout wip-stack
git reset --hard main
git merge --no-ff -m "Merge branch 'local-only'" local-only

# Put the caller's WIP back before the AAB build (so anything they were
# actively testing is in the tree again). If the pop conflicts we still want
# to know, so no `|| true` here.
if [ "$DIRTY" = "1" ]; then
    git stash pop
fi

if [ "$SYNC_ONLY" = "0" ]; then
    # Build the shipping AAB from wip-stack — the ../slint patch is in the
    # crate graph, so pre-release Slint fixes ship with the release.
    #
    # Silent-fallback guard: if the local ../slint deps stop resolving (a
    # transitive conflict or a version drift), cargo drops the patch and quietly
    # falls back to crates.io slint, only warning on stderr. Force a resolve now
    # and refuse to build if any slint patch ended up unused — we'd otherwise
    # ship an AAB without the pre-release Slint fixes.
    cargo metadata --format-version 1 >/dev/null
    if grep -A1 '^\[\[patch.unused\]\]' Cargo.lock | grep -qE '^name = "(i-)?slint'; then
        echo "release.sh: local slint patch fell out of the crate graph — refusing to build AAB" >&2
        echo "  fix: cd .. && cargo update -p cfg_aliases -p slint -p slint-build (or similar)" >&2
        exit 1
    fi
    ./build_bundle.sh
    echo
    echo "Released v$NEW_VERSION (versionCode $NEW_VC)."
    echo "Upload /sdcard/Download/app-release.aab via the Play Console (using Firefox, broken in Chrome)."
else
    echo
    echo "Synced main with wip-stack features. wip-stack rebuilt on new main + local-only."
fi
