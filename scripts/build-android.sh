#!/usr/bin/env bash
# Build the debug or release APK, or an App Bundle with --aab.
#
# Usage: scripts/build-android.sh [debug|release] [--apk] [--aab]
#
# Run it through `just build-debug-android` / `just build-release-android`,
# which enter `nix develop .#android` for the SDK, NDK, JDK, Flutter and Rust.
# CI does the same in .github/actions/android-build.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

MODE="${1:-debug}"
shift || true
case "$MODE" in
  debug) RUST_PROFILE="release-dev" ;;
  release) RUST_PROFILE="release" ;;
  *) echo "error: unknown build mode '$MODE' (expected 'debug' or 'release')" >&2; exit 1 ;;
esac
FORMATS=()
for arg in "$@"; do
  case "$arg" in
    --apk) FORMATS+=("apk") ;;
    --aab) FORMATS+=("aab") ;;
    *) echo "error: unknown flag '$arg' (expected '--apk' or '--aab')" >&2; exit 1 ;;
  esac
done
[ ${#FORMATS[@]} -gt 0 ] || FORMATS=("apk")
if [ -z "${ANDROID_NDK_HOME:-}" ]; then
  echo "error: ANDROID_NDK_HOME is not set; use 'just build-$MODE-android'" >&2
  exit 1
fi

# Debug builds must keep the same signing key. A phone refuses an update signed
# with a different one, and uninstalling the app first deletes its wallet. So the
# key lives outside the checkout, and the first build adopts the one that the
# former Docker builds kept in .docker-cache (of the main checkout, if this is a
# git worktree).
KEY_WARNING=""
if [ -z "${ANDROID_USER_HOME:-}" ]; then
  export ANDROID_USER_HOME="${XDG_DATA_HOME:-$HOME/.local/share}/ecash-app-android"
  mkdir -p "$ANDROID_USER_HOME"
  key="$ANDROID_USER_HOME/debug.keystore"
  git_dir="$(git rev-parse --path-format=absolute --git-common-dir)"
  for checkout in "$ROOT" "$(dirname "$git_dir")"; do
    docker_key="$checkout/.docker-cache/android/debug.keystore"
    [ -f "$docker_key" ] || continue
    if [ ! -e "$key" ]; then
      echo "Keeping the debug signing key from $docker_key"
      cp "$docker_key" "$key"
    elif ! cmp -s "$docker_key" "$key"; then
      # Happens if the first build ran in a fresh clone. Either key may be the
      # one on the phone, so leave the choice to the developer.
      KEY_WARNING="warning: your former Docker builds used a different signing key than this build.
If your phone refuses the update, do NOT uninstall the app, that deletes its wallet. Run
  cp '$docker_key' '$key'
and build again."
    fi
    break
  done
fi

# The NDK has a single host directory: linux-x86_64, or darwin-x86_64 on any Mac.
NDK_HOST=("$ANDROID_NDK_HOME"/toolchains/llvm/prebuilt/*)
NDK_BIN="${NDK_HOST[0]}/bin"
SYSROOT="${NDK_HOST[0]}/sysroot"
export CC_aarch64_linux_android="$NDK_BIN/aarch64-linux-android23-clang"
export CXX_aarch64_linux_android="$NDK_BIN/aarch64-linux-android23-clang++"
export AR_aarch64_linux_android="$NDK_BIN/llvm-ar"
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$NDK_BIN/aarch64-linux-android23-clang"
export CFLAGS_aarch64_linux_android="--sysroot=$SYSROOT"
export CXXFLAGS_aarch64_linux_android="--sysroot=$SYSROOT"
export BINDGEN_EXTRA_CLANG_ARGS_aarch64_linux_android="--sysroot=$SYSROOT -I$SYSROOT/usr/include -I$SYSROOT/usr/include/aarch64-linux-android"

# Keep the paths of this machine out of the binaries, so that everybody gets the
# same ones. See docs/verifying-releases.md.
CARGO_DIR="${CARGO_HOME:-$HOME/.cargo}"
CARGO_ENCODED_RUSTFLAGS="$(printf '%s\x1f%s' "--remap-path-prefix=$CARGO_DIR=/cargo" "--remap-path-prefix=$ROOT=/ecash-app")"
export CARGO_ENCODED_RUSTFLAGS
CFLAGS_aarch64_linux_android+=" -ffile-prefix-map=$CARGO_DIR=/cargo -ffile-prefix-map=$ROOT=/ecash-app"
CXXFLAGS_aarch64_linux_android+=" -ffile-prefix-map=$CARGO_DIR=/cargo -ffile-prefix-map=$ROOT=/ecash-app"

export ANDROID_NDK_ROOT="$ANDROID_NDK_HOME"
export ANDROID_NDK="$ANDROID_NDK_HOME"

# The former Docker builds saw the checkout as /workspace and recorded its build/
# in here. Gradle would fail trying to write to it. Only match that exact path:
# a checkout in ~/workspace must not lose its build/ every time.
if [ "$ROOT" != "/workspace" ] &&
  grep -rqsE "(^|[^[:alnum:]_.-])/workspace/build/" build/.cxx build/app/intermediates/flutter; then
  echo "Removing build/, which is left over from a Docker build"
  rm -rf "$ROOT/build"
fi

# aws-lc builds with CMake, which cannot switch compilers in an existing build
# directory: after an NDK update it fails with "Could not find Go".
for cache in rust/ecashapp/target/aarch64-linux-android/*/build/aws-lc-sys-*/out/build/CMakeCache.txt; do
  [ -f "$cache" ] || continue
  grep -qF "=$NDK_BIN/" "$cache" || rm -rf "$(dirname "$cache")"
done

flutter pub get

# THIN_LTO is set by android-release.yml. It goes through rustc flags, which reach
# the final crate only. CARGO_PROFILE_RELEASE_LTO would recompile every dependency.
RUSTC_ARGS=()
if [ -n "${THIN_LTO:-}" ] && [ "$MODE" = "release" ]; then
  RUSTC_ARGS=(-- -C lto=thin)
fi

JNI_LIBS_DIR="$ROOT/android/app/src/main/jniLibs/arm64-v8a"
mkdir -p "$JNI_LIBS_DIR"
# Some library names contain a hash, so old ones would pile up in the APK.
rm -f "$JNI_LIBS_DIR"/*.so
(
  cd rust/ecashapp
  cargo ndk -t arm64-v8a -P 23 -o "$JNI_LIBS_DIR" \
    rustc --lib --crate-type cdylib --profile "$RUST_PROFILE" --target aarch64-linux-android \
    ${RUSTC_ARGS[@]+"${RUSTC_ARGS[@]}"}
)
# cargo-ndk nests its output in an ABI directory of its own.
find "$JNI_LIBS_DIR" -mindepth 2 -type f -name '*.so' -exec mv {} "$JNI_LIBS_DIR" \;
find "$JNI_LIBS_DIR" -mindepth 1 -type d -empty -delete
# `install`, not `cp`: files from the Nix store are read-only, and a later build
# could not overwrite a read-only copy.
install -m 755 "$SYSROOT/usr/lib/aarch64-linux-android/libc++_shared.so" "$JNI_LIBS_DIR/"

VERSION="$(sed -n 's/^version: *\([^+]*\).*/\1/p' pubspec.yaml)"
NAME="ecashapp-$VERSION-$MODE-$(date +%Y%m%d-%H%M%S)"
for format in "${FORMATS[@]}"; do
  if [ "$format" = "aab" ]; then
    flutter build appbundle "--$MODE"
    out_dir="build/app/outputs/bundle/$MODE"
  else
    flutter build apk "--$MODE"
    out_dir="build/app/outputs/flutter-apk"
  fi
  mv "$out_dir/app-$MODE.$format" "$out_dir/$NAME.$format"
  echo "Build complete: $out_dir/$NAME.$format"
done
if [ "$MODE" = "debug" ] && [ -n "$KEY_WARNING" ]; then
  echo "$KEY_WARNING" >&2
fi
