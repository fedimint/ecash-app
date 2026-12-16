#!/bin/bash
set -e

# Usage: scripts/package-linux.sh [release|release-dev]
PROFILE="${1:-release}"
case "$PROFILE" in
  release|release-dev) ;;
  *) echo "error: unknown profile '$PROFILE' (expected 'release' or 'release-dev')" >&2; exit 1 ;;
esac

# Clean previous build artifacts
rm -rf build/linux AppDir *.AppImage

# Build Rust library (cdylib only; Linux does not use the staticlib)
cargo rustc --lib --crate-type cdylib --profile "$PROFILE" \
  --manifest-path rust/ecashapp/Cargo.toml --target-dir rust/ecashapp/target

# Build Flutter app
flutter pub get
flutter build linux --release

# Copy Rust library AFTER flutter build (flutter build wipes bundle/lib/)
cp "rust/ecashapp/target/${PROFILE}/libecashapp.so" build/linux/x64/release/bundle/lib/

# Create AppDir structure
mkdir -p AppDir/usr/share/icons/hicolor/512x512/apps
mkdir -p AppDir/usr/share/metainfo
mkdir -p AppDir/usr/share/applications

# Copy bundle and assets
cp -r build/linux/x64/release/bundle/* AppDir/
cp linux/runner/ecash-app.png AppDir/usr/share/icons/hicolor/512x512/apps/
cp linux/runner/ecash-app.png AppDir/ecash-app.png
cp linux/runner/org.fedimint.app.desktop AppDir/
cp linux/runner/org.fedimint.app.desktop AppDir/usr/share/applications/
cp linux/appstream/org.fedimint.app.appdata.xml AppDir/usr/share/metainfo/
ln -sf ecashapp AppDir/AppRun

# Validate AppStream metadata offline. appimagetool's built-in validation also
# checks that every <url> is reachable, which makes the build fail whenever a
# site rejects CI runners (e.g. ecash.love returning 403 to GitHub Actions IPs).
appstreamcli validate-tree --no-net AppDir

# Package AppImage (--no-appstream: already validated above, without network)
VERSION=$(grep "^version:" pubspec.yaml | cut -d" " -f2)
ARCH=x86_64 appimagetool --no-appstream AppDir "ecash-app-${VERSION}-x86_64.AppImage"
