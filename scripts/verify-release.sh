#!/usr/bin/env bash
# Rebuild a release from its tag and check that the published APK is the same.
#
# Usage: just verify-release v0.13.0 [path/to/downloaded.apk]
#
# Without a path it downloads the APK from the GitHub release. See
# docs/verifying-releases.md.
set -euo pipefail

REPO="fedimint/ecash-app"
# The Dart compiler records the path of the checkout, so the build has to run at
# the same path as in CI (.github/actions/android-build).
BUILD_DIR="/tmp/ecash-app"

TAG="${1:-}"
APK="${2:-}"
if [ -z "$TAG" ]; then
  echo "usage: just verify-release <tag> [path/to/downloaded.apk]" >&2
  exit 2
fi
if [ "$(uname -sm)" != "Linux x86_64" ]; then
  echo "error: releases are built on x86_64 Linux and can only be verified there" >&2
  exit 2
fi
if [ -e "$BUILD_DIR" ]; then
  echo "error: $BUILD_DIR already exists. Remove it and try again." >&2
  exit 2
fi

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

if [ -z "$APK" ]; then
  url="$(curl -fsSL "https://api.github.com/repos/$REPO/releases/tags/$TAG" |
    jq -r 'first(.assets[] | select(.name | endswith(".apk")) | .browser_download_url) // empty')"
  if [ -z "$url" ]; then
    echo "error: the GitHub release $TAG has no APK" >&2
    exit 2
  fi
  APK="$WORK/${url##*/}"
  echo "Downloading $url"
  curl -fL --progress-bar -o "$APK" "$url"
fi

git clone --quiet --depth 1 --branch "$TAG" "https://github.com/$REPO" "$BUILD_DIR"
COMMIT="$(git -C "$BUILD_DIR" rev-parse HEAD)"
if ! grep -qs "remap-path-prefix" "$BUILD_DIR/scripts/build-android.sh"; then
  echo "error: $TAG is older than reproducible builds and cannot be verified" >&2
  rm -rf "$BUILD_DIR"
  exit 2
fi

echo "Building $TAG ($COMMIT). This takes a while."
(
  cd "$BUILD_DIR"
  unset THIN_LTO
  nix develop .#android --command ./scripts/build-android.sh release
)
OURS=("$BUILD_DIR"/build/app/outputs/flutter-apk/ecashapp-*-release-*.apk)

echo
echo "Published APK: $(sha256sum "$APK" | cut -d' ' -f1)"
# Our build is unsigned. Copy the published signature onto it: it only fits if
# every other byte is the same, and then the two files are identical.
if apksigcopier copy "$APK" "${OURS[0]}" "$WORK/ours.apk" 2>"$WORK/error" && cmp -s "$APK" "$WORK/ours.apk"; then
  echo "Our build:     $(sha256sum "$WORK/ours.apk" | cut -d' ' -f1) (with the published signature)"
  echo
  echo "MATCH: the published APK was built from commit $COMMIT"
  rm -rf "$BUILD_DIR"
  exit 0
fi

cat "$WORK/error" >&2
echo "NO MATCH. Files that differ:"
mkdir "$WORK/published" "$WORK/ours"
# A damaged APK makes unzip fail, but it still unpacks what it can.
unzip -q "$APK" -d "$WORK/published" || true
unzip -q "${OURS[0]}" -d "$WORK/ours" || true
(cd "$WORK" && diff -rq published ours) || true
echo "Our build is in $BUILD_DIR/build/app/outputs/flutter-apk"
exit 1
