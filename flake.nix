{
  inputs = {
    flake-utils.url = "github:numtide/flake-utils";
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-25.11";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      flake-utils,
      nixpkgs,
      rust-overlay,
      ...
    }:
    flake-utils.lib.eachDefaultSystem (
      system:
      let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [ rust-overlay.overlays.default ];
          # For the Android SDK.
          config = {
            allowUnfree = true;
            android_sdk.accept_license = true;
          };
        };
        inherit (pkgs) lib stdenv;

        # The same version CI and local rustup use. After bumping it to a
        # release newer than the lock file, run `nix flake update rust-overlay`.
        rustVersion = (lib.importTOML ./rust-toolchain.toml).toolchain.channel;
        rustWith = extensions: pkgs.rust-bin.stable.${rustVersion}.minimal.override { inherit extensions; };

        # Reproducibly install flutter_rust_bridge_codegen via Rust
        flutter_rust_bridge_codegen = pkgs.rustPlatform.buildRustPackage rec {
          name = "flutter_rust_bridge";

          src = pkgs.fetchFromGitHub {
            owner = "fzyzcjy";
            repo = name;
            rev = "v2.9.0";
            sha256 = "sha256-3Rxbzeo6ZqoNJHiR1xGR3wZ8TzUATyowizws8kbz0pM=";
          };

          cargoHash = "sha256-efMA8VJaQlqClAmjJ3zIYLUfnuj62vEIBKsz0l3CWxA=";

          # For some reason flutter_rust_bridge unit tests are failing
          doCheck = false;
        };

        # Linters CI runs through `nix develop .#lint` (see checks.yml).
        lintTools = [
          pkgs.ast-grep
          pkgs.jq # scripts/check-translations.sh
          pkgs.just
        ];

        # What the native dependencies (aws-lc, ring, RocksDB) need to compile.
        # RocksDB is deliberately not taken from nixpkgs: librocksdb-sys
        # generates its bindings from the headers of the version it bundles, and
        # linking any other version against them is undefined behaviour.
        nativeBuildTools = [
          pkgs.cmake
          pkgs.rustPlatform.bindgenHook
        ];

        flutterTools = [
          pkgs.flutter
          pkgs.just
        ];

        # Gradle installs any SDK package it misses into the SDK itself, which
        # fails in the read-only Nix store, so everything it wants must be here.
        androidNdkVersion = "27.3.13750724"; # android/app/build.gradle.kts
        androidBuildTools = "35.0.0";
        androidSdk =
          (pkgs.androidenv.composeAndroidPackages {
            platformVersions = [
              "34"
              "35"
              "36"
            ];
            buildToolsVersions = [
              "34.0.0" # the Android Gradle plugin's default
              androidBuildTools
            ];
            cmakeVersions = [ "3.22.1" ];
            includeNDK = true;
            ndkVersions = [ androidNdkVersion ];
          }).androidsdk;
        androidHome = "${androidSdk}/libexec/android-sdk";

        # The launcher at the start of every AppImage.
        appimageRuntime = pkgs.fetchurl {
          url = "https://github.com/AppImage/type2-runtime/releases/download/20251108/runtime-x86_64";
          hash = "sha256-L8qLRDySUQ8Ug6iD9gBhrQm0a5eLJjHIB82HOkfsJg0=";
        };

        # Flutter builds Linux apps with clang specifically. Without one here it
        # silently picks up the host's, or fails where there is none.
        mkShell = pkgs.mkShell.override { stdenv = pkgs.clangStdenv; };

        # Outside NixOS, an app built in this shell cannot find the GPU driver:
        # Nix's loader does not search /usr/lib, so `flutter run` would abort with
        # "No provider of eglGetPlatformDisplayEXT found". NVIDIA's driver has to
        # match the kernel module, so link to the host's; for everything else use
        # Mesa from nixpkgs. Only wraps `flutter`, because these libraries would
        # break host programs started from the shell.
        flutterWithHostGpu = pkgs.writeShellScriptBin "flutter" ''
          if [ -e /run/opengl-driver ]; then
            : # NixOS
          elif [ -r /proc/driver/nvidia/version ]; then
            driver=$(cat /sys/module/nvidia/version)
            links="''${XDG_CACHE_HOME:-$HOME/.cache}/ecash-app-nix/nvidia-$driver"
            mkdir -p "$links"
            for dir in /usr/lib/${stdenv.hostPlatform.uname.processor}-linux-gnu /usr/lib64 /usr/lib; do
              [ -e "$dir/libEGL_nvidia.so.0" ] || continue
              ln -sf "$dir"/lib*_nvidia.so* "$dir"/libnvidia-*.so* "$links/"
              break
            done
            export LD_LIBRARY_PATH="$links:${
              lib.makeLibraryPath [
                pkgs.libdrm
                pkgs.libgbm
                pkgs.wayland
                pkgs.xorg.libX11
                pkgs.xorg.libXext
                pkgs.xorg.libxcb
              ]
            }''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
          else
            export __EGL_VENDOR_LIBRARY_FILENAMES=${pkgs.mesa}/share/glvnd/egl_vendor.d/50_mesa.json
            export LIBGL_DRIVERS_PATH=${pkgs.mesa}/lib/dri
            export GBM_BACKENDS_PATH=${pkgs.mesa}/lib/gbm
            export LD_LIBRARY_PATH="${pkgs.mesa}/lib''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
          fi
          exec ${pkgs.flutter}/bin/flutter "$@"
        '';
      in
      {
        # `default` is for development. The others are small, single-purpose
        # shells so that a CI job only downloads what it uses.
        devShells = {
          default = mkShell {
            packages =
              # First, so that it shadows the plain `flutter` in flutterTools.
              lib.optional stdenv.isLinux flutterWithHostGpu
              ++ lintTools
              ++ nativeBuildTools
              ++ flutterTools
              ++ [
                (rustWith [
                  "clippy"
                  "rust-analyzer"
                  "rust-src"
                  "rustfmt"
                ])
                flutter_rust_bridge_codegen
                pkgs.cargo-expand
              ]
              ++ lib.optionals stdenv.isLinux [
                (pkgs.appimage-run.override {
                  extraPkgs = pkgs: [
                    pkgs.libepoxy
                    pkgs.gtk3
                  ];
                })
              ];

            FLUTTER_SUPPRESS_ANALYTICS = "true";

            shellHook = ''
              export ROOT="$PWD"

              if [ -d .git ]; then
                ln -sf "$PWD/scripts/git-hooks/pre-commit.sh" .git/hooks/pre-commit
              fi
              # Ensure flutter deps are resolved (needed for dart format in pre-commit hook)
              if [ ! -f .dart_tool/package_config.json ]; then
                echo "Running flutter pub get (first-time setup)..."
                flutter pub get > /dev/null 2>&1
              fi
            '';
          };

          lint = pkgs.mkShell {
            packages = lintTools;
          };

          rust = mkShell {
            packages = nativeBuildTools ++ [
              (rustWith [
                "clippy"
                "rustfmt"
              ])
              pkgs.just
            ];
          };

          # For the AppImage.
          linux = mkShell {
            packages =
              nativeBuildTools
              ++ flutterTools
              ++ [
                (rustWith [ ])
                pkgs.appstream
                # Flutter prefers the system's versions of these three to its own, and
                # the order of the linked libraries depends on that of pkg-config.
                pkgs.gitMinimal
                pkgs.ninja
                pkgs.pkg-config
                pkgs.patchelf
                pkgs.squashfsTools
              ];

            APPIMAGE_RUNTIME = appimageRuntime;
            FLUTTER_SUPPRESS_ANALYTICS = "true";
          };

          android = mkShell {
            packages =
              nativeBuildTools
              ++ flutterTools
              ++ [
                (pkgs.rust-bin.stable.${rustVersion}.minimal.override {
                  targets = [ "aarch64-linux-android" ];
                })
                androidSdk
                pkgs.cargo-ndk
                pkgs.jdk17
              ];

            ANDROID_HOME = androidHome;
            ANDROID_NDK_HOME = "${androidHome}/ndk/${androidNdkVersion}";
            JAVA_HOME = pkgs.jdk17.home;
            GRADLE_OPTS = lib.concatStringsSep " " [
              # Flutter prefers the JDK of an installed Android Studio to JAVA_HOME,
              # and another JDK compiles to different bytecode.
              "-Dorg.gradle.java.home=${pkgs.jdk17.home}"
              # The aapt2 Gradle downloads from Maven does not run on NixOS.
              "-Dorg.gradle.project.android.aapt2FromMavenOverride=${androidHome}/build-tools/${androidBuildTools}/aapt2"
            ];
            FLUTTER_SUPPRESS_ANALYTICS = "true";
          };

          # For `just verify-release`, which builds in the release's own shell.
          verify = pkgs.mkShellNoCC {
            packages = [
              pkgs.apksigcopier
              pkgs.curl
              pkgs.gitMinimal
              pkgs.jq
              pkgs.squashfsTools
              pkgs.unzip
            ];
            APPIMAGE_RUNTIME = appimageRuntime;
          };

          flutter = pkgs.mkShell {
            packages = flutterTools;
            FLUTTER_SUPPRESS_ANALYTICS = "true";
          };
        };
      }
    );
}
