#!/bin/sh
# Automates the per-release steps in docs/RELEASE_HOWTO.md.
#
# Bumps versionName (Cargo.toml) and versionCode (app/build.gradle), builds &
# packages the signed App Bundle, then commits, tags, and pushes. Upload to
# the Play Console is still manual.
#
# Usage:
#   ./new_version.sh           # patch bump: 1.0.3 -> 1.0.4
#   ./new_version.sh 1.1.0     # set versionName explicitly
set -e
cd "$(dirname "$0")"

# 0. Releases only ship from main; a bare `git push` below would push whatever
#    branch is checked out, so refuse anything else up front rather than tag
#    (and then push) a WIP branch.
BRANCH=$(git symbolic-ref --short HEAD 2>/dev/null || echo "")
if [ "$BRANCH" != "main" ]; then
    echo "new_version.sh: refusing to release from '$BRANCH'; check out main first or use ./release.sh." >&2
    exit 1
fi

# 1. Bump versionName in Cargo.toml (single source of truth — Gradle and the
#    in-app footer both pick it up from there).
CURRENT_VERSION=$(sed -n 's/^version = "\([^"]*\)".*/\1/p' Cargo.toml | head -1)
[ -n "$CURRENT_VERSION" ] || { echo "Could not read version from Cargo.toml" >&2; exit 1; }
if [ -n "$1" ]; then
    NEW_VERSION="$1"
else
    NEW_VERSION=$(echo "$CURRENT_VERSION" | awk -F. '{printf "%d.%d.%d", $1, $2, $3+1}')
fi
sed -i "s/^version = \"$CURRENT_VERSION\"/version = \"$NEW_VERSION\"/" Cargo.toml

# 2. Bump versionCode in app/build.gradle. Play burns each uploaded code, so
#    every .aab needs a fresh integer.
CURRENT_VC=$(sed -n 's/.*versionCode = \([0-9][0-9]*\).*/\1/p' app/build.gradle)
[ -n "$CURRENT_VC" ] || { echo "Could not read versionCode from app/build.gradle" >&2; exit 1; }
NEW_VC=$((CURRENT_VC + 1))
sed -i "s/versionCode = $CURRENT_VC/versionCode = $NEW_VC/" app/build.gradle

# 3. Build the Rust lib and package the signed App Bundle. cargo build inside
#    build_bundle.sh also refreshes Cargo.lock to match the new version.
./build_bundle.sh

# 4. Commit (message = bare version), tag vX.Y.Z, push commit and tag.
git add Cargo.toml Cargo.lock app/build.gradle
git commit -m "$NEW_VERSION"
git tag -a "v$NEW_VERSION" -m "$NEW_VERSION"
git push origin main
git push origin "v$NEW_VERSION"

echo
echo "Released v$NEW_VERSION (versionCode $NEW_VC)."
echo "Now upload /sdcard/Download/app-release.aab via the Play Console using Firefox (broken in Chrome)."
