# Contributing

## Linux Development
Ecash App uses nix and nix flakes to manage dependencies and build the project.

First, install nix

```bash
curl --proto '=https' --tlsv1.2 -sSf -L https://install.determinate.systems/nix | sh -s -- install
```

Then enter the nix developer environment.

```bash
nix develop
```

To generate the Flutter bindings for the rust code, simply run
```bash
just generate
just build-linux
```

To run the app on Linux, simply run
```bash
just run
```

Done! This will launch Ecash App on Linux.

## Android Development

Build a debug APK and install it on a phone that has USB debugging enabled:

```bash
just build-debug-android
nix develop .#android --command adb install -r "$(ls -t build/app/outputs/flutter-apk/*.apk | head -1)"
```

Debug builds are signed with the key in `~/.local/share/ecash-app-android`. Keep it: a
phone refuses updates signed with a different key, and uninstalling the app deletes its
wallet.

If you used the former Docker build, make your first build in that same checkout, so that
it picks up your existing key from `.docker-cache/android`. On a new machine or in a fresh
clone, copy that `debug.keystore` to the folder above first.

## Linux AppImage

```bash
just build-appimage                # or: just build-appimage release-dev
```

The result has to run on Ubuntu 22.04 and newer, without Nix. `scripts/package-linux.sh`
makes the app use the system's libraries, and fails if it needs a newer glibc.

## Testing

Both suites run on every pull request via `.github/workflows/test.yml` and
`.github/workflows/checks.yml`. Run them locally before opening one:

```bash
just test                          # Flutter/Dart tests in test/
cd rust/ecashapp && cargo test     # Rust tests, in src/<module>/tests.rs
```

Rust unit tests for `src/foo.rs` live in their own file, `src/foo/tests.rs`,
declared from `foo.rs` with `#[cfg(test)] mod tests;`. Don't add inline
`mod tests { ... }` blocks to source files.

The same workflows also gate `cargo fmt --check`, `cargo clippy -- -D warnings`,
`dart format --set-exit-if-changed lib/`, `./scripts/check-translations.sh`, and
the ast-grep rules in `.config/ast-grep/rules/` (`just lint-ast-grep`).
Clippy also rejects `.unwrap()` outside tests; use `.expect("why it can't fail")`.
Together these are much faster than a platform build, so prefer them for
verifying a change.

- [LNURLw testing guide](lnurlw-testing.md) — automated coverage plus manual end-to-end steps
- [QA checklist](qa-checklist.md) — manual pre-release test matrix