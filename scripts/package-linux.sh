#!/usr/bin/env bash
# Build the Linux AppImage.
#
# Usage: scripts/package-linux.sh [release|release-dev]
#
# Run it through `just build-appimage`, which enters `nix develop .#linux`. CI does
# the same in .github/workflows/linux-release.yml.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

PROFILE="${1:-release}"
case "$PROFILE" in
  release|release-dev) ;;
  *) echo "error: unknown profile '$PROFILE' (expected 'release' or 'release-dev')" >&2; exit 1 ;;
esac
if [ -z "${APPIMAGE_RUNTIME:-}" ]; then
  echo "error: APPIMAGE_RUNTIME is not set; use 'just build-appimage'" >&2
  exit 1
fi

# The oldest glibc the AppImage has to run on: Ubuntu 22.04.
MAX_GLIBC="2.35"

APP_DIR="$ROOT/build/AppDir"
# Flutter skips the steps that flutter_build lists as finished, even if their
# results in build/ are gone.
rm -rf "$ROOT/build/linux" "$APP_DIR" "$ROOT/.dart_tool/flutter_build"

# Keep the paths of this machine out of the binaries, as in build-android.sh.
CARGO_DIR="${CARGO_HOME:-$HOME/.cargo}"
CARGO_ENCODED_RUSTFLAGS="$(printf '%s\x1f%s' "--remap-path-prefix=$CARGO_DIR=/cargo" "--remap-path-prefix=$ROOT=/ecash-app")"
export CARGO_ENCODED_RUSTFLAGS
export CFLAGS="-ffile-prefix-map=$CARGO_DIR=/cargo -ffile-prefix-map=$ROOT=/ecash-app"
export CXXFLAGS="$CFLAGS"

mkdir -p build
rm -f build/glibc_compat*.o
"${CC:-cc}" -O2 -fPIC -c linux/glibc_compat.c -o build/glibc_compat.o
# Cargo only looks at the arguments, not at the file. With the hash in its name,
# Cargo links the library again when the file changes.
COMPAT="$ROOT/build/glibc_compat-$(sha256sum build/glibc_compat.o | cut -c1-16).o"
mv build/glibc_compat.o "$COMPAT"
cargo rustc --lib --crate-type cdylib --profile "$PROFILE" \
  --manifest-path rust/ecashapp/Cargo.toml --target-dir rust/ecashapp/target \
  -- -C "link-arg=$COMPAT"

flutter pub get
flutter build linux --release

BUNDLE="$ROOT/build/linux/x64/release/bundle"
mkdir -p "$APP_DIR/usr/share/icons/hicolor/512x512/apps" "$APP_DIR/usr/share/metainfo" \
  "$APP_DIR/usr/share/applications"
cp -r "$BUNDLE"/. "$APP_DIR"
cp "rust/ecashapp/target/$PROFILE/libecashapp.so" "$APP_DIR/lib/"
cp linux/runner/ecash-app.png "$APP_DIR/usr/share/icons/hicolor/512x512/apps/"
cp linux/runner/ecash-app.png linux/runner/org.fedimint.app.desktop "$APP_DIR"
cp linux/runner/org.fedimint.app.desktop "$APP_DIR/usr/share/applications/"
cp linux/appstream/org.fedimint.app.appdata.xml "$APP_DIR/usr/share/metainfo/"
ln -s ecashapp "$APP_DIR/AppRun"
ln -s ecash-app.png "$APP_DIR/.DirIcon"
# Files from the Nix store are read-only.
chmod -R u=rwX,go=rX "$APP_DIR"
# Two thirds of the download would be debug info. Gradle strips the APK, too.
strip --strip-debug "$APP_DIR/lib/libecashapp.so"

# Use the loader and the libraries of the user's system, not those in /nix/store.
patchelf --set-interpreter /lib64/ld-linux-x86-64.so.2 --set-rpath "\$ORIGIN/lib" "$APP_DIR/ecashapp"
for lib in "$APP_DIR"/lib/*.so; do
  patchelf --set-rpath "\$ORIGIN" "$lib"
done

for file in "$APP_DIR/ecashapp" "$APP_DIR"/lib/*.so; do
  glibc="$(objdump -T "$file" | grep -oE 'GLIBC_[0-9.]+' | sort -uV | tail -1 | cut -d_ -f2 || true)"
  if [ "$(printf '%s\n' "$MAX_GLIBC" "${glibc:-0}" | sort -V | tail -1)" != "$MAX_GLIBC" ]; then
    echo "error: ${file##*/} needs glibc $glibc, but the AppImage has to run with $MAX_GLIBC." >&2
    echo "These functions need it; see linux/glibc_compat.c:" >&2
    objdump -T "$file" | grep -F "GLIBC_$glibc" >&2
    exit 1
  fi
done

appstreamcli validate-tree --no-net "$APP_DIR"

# An AppImage is a launcher followed by a squashfs image.
VERSION="$(sed -n 's/^version: *//p' pubspec.yaml)"
OUT="ecash-app-$VERSION-x86_64.AppImage"
rm -f ./*.AppImage build/app.squashfs
# SOURCE_DATE_EPOCH, which the Nix shell sets, cannot be combined with -all-time.
env -u SOURCE_DATE_EPOCH mksquashfs "$APP_DIR" build/app.squashfs \
  -quiet -no-progress -root-owned -no-xattrs -mkfs-time 0 -all-time 0 -comp zstd -b 128K
cat "$APPIMAGE_RUNTIME" build/app.squashfs > "$OUT"
chmod +x "$OUT"
echo "Build complete: $OUT"
