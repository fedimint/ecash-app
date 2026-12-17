#!/usr/bin/env bash
# Rebuild a release from its tag and check that the published files are the same.
#
# Usage: just verify-release v0.13.0 [path/to/downloaded.apk or .AppImage]
#
# Without a path it downloads and checks both the APK and the AppImage from the
# GitHub release. See docs/verifying-releases.md.
set -euo pipefail
# Also stop on errors inside of "$(...)".
shopt -s inherit_errexit

REPO="fedimint/ecash-app"
# The Dart compiler records the path of the checkout, so the build has to run at
# the same path as in CI (.github/actions/android-build and linux-release.yml).
BUILD_DIR="/tmp/ecash-app"

TAG="${1:-}"
FILE="${2:-}"
if [ -z "$TAG" ]; then
  echo "usage: just verify-release <tag> [path/to/downloaded.apk or .AppImage]" >&2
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
case "$FILE" in
  "") KINDS=(apk AppImage) ;;
  *.apk) KINDS=(apk) ;;
  *.AppImage) KINDS=(AppImage) ;;
  *) echo "error: $FILE is neither an .apk nor an .AppImage" >&2; exit 2 ;;
esac

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

# Prints the path of the published file with the extension $1.
download() {
  local url
  url="$(curl -fsSL "https://api.github.com/repos/$REPO/releases/tags/$TAG" |
    jq -r --arg ext ".$1" 'first(.assets[] | select(.name | endswith($ext)) | .browser_download_url) // empty')"
  if [ -z "$url" ]; then
    echo "error: the GitHub release $TAG has no .$1 file" >&2
    return 1
  fi
  echo "Downloading $url" >&2
  curl -fL --progress-bar -o "$WORK/${url##*/}" "$url"
  echo "$WORK/${url##*/}"
}

# Builds the file with the extension $1 in a new checkout of the tag.
build() {
  git clone --quiet --depth 1 --branch "$TAG" "https://github.com/$REPO" "$BUILD_DIR"
  COMMIT="$(git -C "$BUILD_DIR" rev-parse HEAD)"
  local script="build-android.sh" shell="android"
  [ "$1" = "AppImage" ] && script="package-linux.sh" && shell="linux"
  if ! grep -qs "remap-path-prefix" "$BUILD_DIR/scripts/$script"; then
    echo "error: the .$1 of $TAG is older than reproducible builds and cannot be verified" >&2
    rm -rf "$BUILD_DIR"
    return 1
  fi
  echo "Building the .$1 of $TAG ($COMMIT). This takes a while."
  (
    cd "$BUILD_DIR"
    unset THIN_LTO
    nix develop ".#$shell" --command "./scripts/$script" release
  )
}

# Unpacks $1 into the directory $2, to list what differs.
unpack() {
  mkdir "$2"
  # A damaged file makes these fail, but they still unpack what they can.
  case "$1" in
    *.apk) unzip -q "$1" -d "$2" || true ;;
    *) unsquashfs -quiet -no-progress -force -dest "$2" -offset "$(wc -c < "$APPIMAGE_RUNTIME")" "$1" || true ;;
  esac
}

# Compares the published file $2 with our build. $1 is the extension.
verify() {
  local kind="$1" published="$2" ours note=""
  build "$kind"
  if [ "$kind" = "apk" ]; then
    # Our build is unsigned. Copy the published signature onto it: it only fits if
    # every other byte is the same, and then the two files are identical.
    local unsigned=("$BUILD_DIR"/build/app/outputs/flutter-apk/ecashapp-*-release-*.apk)
    ours="$WORK/ours.apk"
    apksigcopier copy "$published" "${unsigned[0]}" "$ours" || cp "${unsigned[0]}" "$ours"
    note=" (with the published signature)"
  else
    ours="$(echo "$BUILD_DIR"/ecash-app-*.AppImage)"
  fi

  echo
  echo "Published .$kind: $(sha256sum "$published" | cut -d' ' -f1)"
  echo "Our build:     $(sha256sum "$ours" | cut -d' ' -f1)$note"
  if cmp -s "$published" "$ours"; then
    echo "MATCH: the published .$kind was built from commit $COMMIT"
    rm -rf "$BUILD_DIR"
    return 0
  fi
  echo "NO MATCH. Files that differ:"
  unpack "$published" "$WORK/published"
  unpack "$ours" "$WORK/ours"
  (cd "$WORK" && diff -rq --no-dereference published ours) || true
  echo "Our build is in $BUILD_DIR"
  return 1
}

for kind in "${KINDS[@]}"; do
  if [ -n "$FILE" ]; then
    published="$FILE"
  else
    published="$(download "$kind")"
  fi
  # Stops at the first mismatch, and keeps that build for a closer look. Do not add
  # `||` or `if` here: bash would then ignore errors inside of the function.
  verify "$kind" "$published"
done
