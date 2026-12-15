#!/usr/bin/env bash
set -e

# This script builds the Docker image and then builds the APK or AAB
# Run from the project root: ./docker/build-apk.sh [debug|release] [--aab]

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
BUILD_MODE="${1:-debug}"
shift || true

# Parse flags
BUILD_FORMAT="apk"
for arg in "$@"; do
    case "$arg" in
        --aab) BUILD_FORMAT="aab" ;;
        *) echo "Unknown flag: $arg"; exit 1 ;;
    esac
done

if [[ "$BUILD_MODE" != "debug" && "$BUILD_MODE" != "release" ]]; then
    echo "Error: Build mode must be 'debug' or 'release'"
    echo "Usage: $0 [debug|release] [--aab]"
    exit 1
fi

echo "==================================="
echo "Ecash App Docker Build"
echo "==================================="
echo "Project root: $PROJECT_ROOT"
echo "Build mode: $BUILD_MODE"
echo "Build format: $BUILD_FORMAT"
echo ""

# Show build configuration
echo "Build configuration:"
if [[ "${REBUILD_IMAGE}" == "1" ]]; then
    echo "  - REBUILD_IMAGE=1: Rebuilding Docker image"
else
    echo "  - Using existing Docker image (set REBUILD_IMAGE=1 to rebuild)"
fi

if [[ "${CLEAN}" == "1" ]]; then
    echo "  - CLEAN=1: Wiping all build caches (Rust, Flutter, Gradle)"
    rm -rf "$PROJECT_ROOT/.docker-cache/gradle"
    rm -rf "$PROJECT_ROOT/.docker-cache/cargo"
else
    echo "  - Using incremental build caches (set CLEAN=1 to wipe)"
fi
echo ""

# Create cache directories (owned by current user)
mkdir -p "$PROJECT_ROOT/.docker-cache/gradle"
mkdir -p "$PROJECT_ROOT/.docker-cache/cargo"
mkdir -p "$PROJECT_ROOT/.docker-cache/android"

# Build the Docker image if it doesn't exist or if forced
IMAGE_NAME="ecash-app-builder"

if ! docker image inspect $IMAGE_NAME &> /dev/null || [[ "${REBUILD_IMAGE}" == "1" ]]; then
    echo "Building Docker image..."
    # Force linux/amd64 so the Android NDK's x86_64 toolchain runs correctly.
    # On Apple Silicon, Docker uses Rosetta to translate x86_64 binaries.
    # On CI (x86_64 Linux) this flag is a no-op.
    EXTRA_BUILD_ARGS=""
    if [[ "$(uname -m)" == "arm64" ]]; then
        # AppImage binaries cannot execute under Rosetta inside Docker containers.
        EXTRA_BUILD_ARGS="--build-arg SKIP_APPIMAGETOOL=true"
    fi
    RUST_VERSION=$(sed -n 's/^channel = "\(.*\)"/\1/p' "$PROJECT_ROOT/rust-toolchain.toml")
    docker build --platform linux/amd64 $EXTRA_BUILD_ARGS \
        --build-arg FLUTTER_VERSION=$(cat "$PROJECT_ROOT/.flutter-version") \
        --build-arg RUST_VERSION="$RUST_VERSION" \
        -t $IMAGE_NAME "$SCRIPT_DIR"
    echo ""
else
    echo "Using existing Docker image: $IMAGE_NAME"
    echo ""
fi

# Remove Flutter build artifacts generated outside Docker — they embed host
# paths (/Users/...) that are incompatible with Docker's /workspace mount.
rm -rf "$PROJECT_ROOT/build/app"

# Backup host's .dart_tool (docker will overwrite with container paths)
if [ -d "$PROJECT_ROOT/.dart_tool" ]; then
    rm -rf "$PROJECT_ROOT/.dart_tool.host"
    mv "$PROJECT_ROOT/.dart_tool" "$PROJECT_ROOT/.dart_tool.host"
fi

echo "Starting build in Docker container..."
docker run --rm \
    --platform linux/amd64 \
    --user "$(id -u):$(id -g)" \
    -v "$PROJECT_ROOT:/workspace" \
    -v "$PROJECT_ROOT/.docker-cache/gradle:/gradle-cache" \
    -v "$PROJECT_ROOT/.docker-cache/cargo:/cargo-cache" \
    -v "$PROJECT_ROOT/.docker-cache/android:/android-home" \
    -w /workspace \
    -e CLEAN="${CLEAN}" \
    -e GRADLE_USER_HOME="/gradle-cache" \
    -e CARGO_HOME="/cargo-cache" \
    -e ANDROID_USER_HOME="/android-home" \
    -e HOME="/workspace" \
    -e FLUTTER_SUPPRESS_ANALYTICS=true \
    -e BUILD_FORMAT="$BUILD_FORMAT" \
    $IMAGE_NAME \
    bash /workspace/docker/entrypoint.sh "$BUILD_MODE"

# Restore host's .dart_tool
rm -rf "$PROJECT_ROOT/.dart_tool"
if [ -d "$PROJECT_ROOT/.dart_tool.host" ]; then
    mv "$PROJECT_ROOT/.dart_tool.host" "$PROJECT_ROOT/.dart_tool"
fi

# Remove .dart-tool telemetry directory created by unified_analytics
rm -rf "$PROJECT_ROOT/.dart-tool"

