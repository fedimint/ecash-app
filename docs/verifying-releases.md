# Verifying Releases

Android releases are reproducible. Building the same tag again gives the same APK, byte for
byte, so anybody can check that the published APK was built from the code in this repository.
It does not show that the code itself is safe.

## How to verify

You need x86_64 Linux, [Nix](contributing.md) and about 20 GB of free disk space. The build
takes about ten minutes on a fast desktop, and longer on a laptop.

```bash
git clone https://github.com/fedimint/ecash-app && cd ecash-app
nix develop .#lint --command just verify-release v0.13.0
```

This rebuilds the tag, downloads the APK from the GitHub release, and prints `MATCH` or the
files that differ. Releases older than v0.13.0 cannot be verified.

To check the app that is installed on your phone, copy its APK to your computer first:

```bash
adb shell pm path org.fedimint.app          # prints package:/data/app/.../base.apk
adb pull /data/app/.../base.apk installed.apk
nix develop .#lint --command just verify-release v0.13.0 "$PWD/installed.apk"
```

## Which downloads can be verified

| Source | |
|---|---|
| GitHub | Yes |
| Zapstore | Yes, it distributes the APK from the GitHub release |
| Google Play | No. Google builds and signs its own APKs from our App Bundle |

The Linux, macOS and iOS apps are not reproducible.

## How it works

An APK contains its signature, and only we can create that. The script builds an unsigned
APK and copies the published signature onto it. The signature covers all other bytes, so it
only fits if both APKs are the same, and then the two files have the same hash.

Three things make the build reproducible:

- `flake.lock` pins every tool, including the Android SDK and the compilers.
- `scripts/build-android.sh` removes the paths of the build machine from the native code.
- Releases are built in `/tmp/ecash-app`, in CI and by the script, because the Dart compiler
  records the path of the checkout.
