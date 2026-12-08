# Mentenaz Wearable

The Android app, built with GPUI. `gpui`, the Android platform and the components come from
[Mentenaz Forge Super](https://github.com/mentenaz/mentenaz.Forge.Super), pinned in `Cargo.toml`.

## Build

Needs the Android SDK and NDK, Java 17, `cargo-ndk`, and the `aarch64-linux-android` Rust target.

```powershell
./build.ps1            # build the library and the APK
./build.ps1 -Install   # and install it on the connected phone
```

The APK is written to `android-app/app/build/outputs/apk/debug/app-debug.apk`.
