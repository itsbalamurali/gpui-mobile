# GPUI Mobile

Mobile platform layer for [GPUI](https://github.com/zed-industries/zed) — run Rust UI apps natively on **iOS** and **Android**.

[![Build & Test](https://github.com/itsbalamurali/gpui-mobile/actions/workflows/ci.yml/badge.svg)](https://github.com/itsbalamurali/gpui-mobile/actions/workflows/ci.yml)

## Overview

Implements the `gpui::Platform` trait for mobile targets, following the same architecture as Zed's desktop platform crates. It builds on the official [`gpui`](https://crates.io/crates/gpui) 0.3.0 and `gpui_renderer_wgpu` 0.3.0 crates from crates.io.

| Platform | Renderer | Text |
|----------|----------|------|
| **iOS** | Metal via wgpu | CoreText |
| **Android** | Vulkan/GL via wgpu | cosmic-text + swash |

**Highlights:** GPU-accelerated rendering, touch input with momentum scrolling, keyboard support, safe area insets, dark mode, and emoji rendering.

## Custom Android hosts

Custom Android hosts should extend `dev.gpui.mobile.GpuiInputActivity` instead of
`android.app.NativeActivity` to receive multistage IME composition through a
native `InputConnection`. Include `GpuiInputActivity.java` and retain the usual
`android.app.lib_name` metadata. For GPUI file prompts, also package
`GpuiPathPicker.java` and register its non-exported Activity as shown in the
example manifest. The picker imports documents into app cache before returning
filesystem paths; it does not require broad storage permissions.

`open_url` and `open_with_system` need `GpuiOpener.java`, and credentials need
`GpuiCredentials.java`. To open files, also register `GpuiOpener` as a provider
with the authority `${applicationId}.gpui.opener`, as shown in the example
manifest. Credentials are encrypted with a key in the Android Keystore, which a
backup does not carry over: exclude `gpui-credentials.xml` from backups, or set
`android:allowBackup="false"`.

## Accessibility (Android)

GPUI's accessibility tree is exposed to TalkBack and to UiAutomator (`uiautomator dump`,
Appium) through [`accesskit_android`](https://crates.io/crates/accesskit_android); there is
nothing to enable in Rust. A GPUI element becomes a node only when it has an id and a role,
for example `div().id("pay").role(gpui::Role::Button).aria_label("Pay")`. The tree is built
only while an accessibility client is connected, so it costs nothing otherwise.

The activity must extend `dev.gpui.mobile.GpuiInputActivity` (see above). It provides
`gpuiA11yHost()`, the view the adapter attaches to, and an `AccessibilityManager` state
listener that tells Rust when a client connects or the last one leaves. A host that does not
extend it needs the same two pieces; without them accessibility stays off and a warning is
logged.

## Android Java sources

Several packages call into small Java helper classes in the `dev.gpui.mobile`
package. They ship with the crate:

- Each package keeps its own helpers in `src/packages/<name>/java/`, for
  example `src/packages/clipboard/java/dev/gpui/mobile/GpuiClipboard.java`.
- Classes used by the core or by more than one package (`GpuiActivity`,
  `GpuiCredentials`, `GpuiInputActivity`, `GpuiOpener`, `GpuiPathPicker`,
  `GpuiPickerActivity`, `GpuiPlatformView`) are in `src/android/java/`.

An app adds the `java` folder of each package it enables to its Gradle source
set.

It also adds `src/android/java` when it uses the shared classes. These
packages need it: `file_selector` and `image_picker` (for
`GpuiPickerActivity`), and `camera`, `video_player`, `webview` and `maps`
(their views are created by `GpuiPlatformView`). So does any app that uses
`GpuiActivity` as its activity.

`src/android/java` compiles on its own. It finds `GpuiMediaSession`,
`GpuiVideoPlayer` and `GpuiCamera` by name at runtime, so the `media_session`,
`video_player` and `camera` folders are needed only when the app uses that
package.

With the `clipboard` feature on, for example:

```kotlin
android {
    sourceSets {
        getByName("main") {
            java.directories.add("<path to gpui-mobile>/src/packages/clipboard/java")
        }
    }
}
```

## Quick Start

### Prerequisites

- **Rust** 1.100+ (the official `gpui-macros` 0.3.0 uses `str::trim_prefix`, stable since 1.100.0)
- **iOS**: macOS + Xcode 15+, [XcodeGen](https://github.com/yonaskolb/XcodeGen) (`brew install xcodegen`)
- **Android**: Android SDK + NDK r25+, [cargo-ndk](https://github.com/nickelc/cargo-ndk) (`cargo install cargo-ndk`)

### Build & Run

```bash
cd example

# iOS
./build.sh ios --device        # or --simulator
./build.sh ios --device --release

# Android
./build.sh android --device    # or --emulator
./build.sh android --device --release
```

### Manual Build

```bash
# iOS
rustup target add aarch64-apple-ios
cd example && cargo build --target aarch64-apple-ios
cd ios && xcodegen generate --spec project.yml
xcodebuild -project GpuiExample.xcodeproj -scheme GpuiExample build

# Android
rustup target add aarch64-linux-android
cd example
cargo ndk -t arm64-v8a -P 31 -o android/gradle/app/src/main/jniLibs build
cd android/gradle && ./gradlew assembleDebug
```

## Platform Support

| Platform | Status | Min Version | GPU Backend |
|----------|--------|-------------|-------------|
| iOS (device + sim) | ✅ | iOS 13.0+ | Metal |
| Android (arm64) | ✅ | API 26+ | Vulkan (preferred), GL ES 3.0 |
| Android (armv7/x86_64) | ⚠️ Untested | API 26+ | Vulkan / GL ES |

## Screenshots

Running on a Motorola Edge 50 Pro (Android, Vulkan):

| Home | Counter | Settings | About |
|------|---------|----------|-------|
| ![Home](screenshots/home.png) | ![Counter](screenshots/counter.png) | ![Settings](screenshots/settings.png) | ![About](screenshots/about.png) |

A demo video is available at [`screenshots/demo.mp4`](screenshots/demo.mp4).

## Example App

The example app includes screens for Home, Counter, About, Settings, Components (Apple Glass + Material Design), Animations, and Shaders.

## Contributing

1. Fork & create a feature branch
2. Ensure all targets compile:
   ```bash
   cargo check
   cargo check --target aarch64-apple-ios
   cargo check --target aarch64-linux-android
   cargo test
   cargo fmt --all
   ```
3. Open a Pull Request

## License

Licensed under any one of:

- [GPL-3.0-or-later](LICENSE-GPL)
- [AGPL-3.0-or-later](LICENSE-AGPL)
- [Apache-2.0](LICENSE-APACHE)

## Acknowledgements

[Zed Industries](https://github.com/zed-industries/zed) (GPUI framework) · [wgpu](https://wgpu.rs/) · [cosmic-text](https://github.com/pop-os/cosmic-text) · [swash](https://github.com/dfrg/swash) · [Google Noto Fonts](https://github.com/googlefonts/noto-emoji)
