<div align="center">

# LumaClip

**A fast, local-first clipboard manager built with Rust and GPUI.**

[![CI](https://github.com/kevinjoy89/LumaClip/actions/workflows/ci.yml/badge.svg)](https://github.com/kevinjoy89/LumaClip/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-MIT-blue.svg)](#license)
[![Rust](https://img.shields.io/badge/rust-1.100.1-orange.svg)](rust-toolchain.toml)
[![GPUI](https://img.shields.io/badge/GPUI-0.3.0-5B6CFF.svg)](crates/gpui-shell/Cargo.toml)

**English** | [简体中文](README.zh-CN.md)

</div>

LumaClip is an open-source desktop clipboard manager for Windows, macOS, and Linux. It keeps a searchable local history of what you copy, restores multiple clipboard formats when available, and stays out of the way until you need it.

## Highlights

- **Quick Picker** opens from a global shortcut so you can search, preview, and restore recent clipboard items with the keyboard or pointer.
- **Multi-format clipboard support** stores and writes back plain text, HTML, RTF, images, files, and URIs as representations of the same item.
- **Local search** uses SQLite FTS5 candidate filtering and fuzzy scoring across content, source applications, URLs, filenames, and CJK text.
- **History management** includes browsing, preview, pinning, deletion, batch cleanup, and short-lived undo for deletions within the current session.
- **Auto-paste** restores the previous foreground window when permissions allow. If pasting fails, the clipboard write-back is kept for manual paste.
- **Privacy-minded capture** checks content before persistence and keeps classified sensitive material out of history files, SQLite, representation files, thumbnails, notifications, and diagnostic logs.
- **Background workers** isolate clipboard I/O, SQLite persistence and search, thumbnail generation, and paste effects from the UI thread.
- **Capability-aware adapters** explain unavailable permissions or desktop features and keep the remaining application usable.

## Project status

LumaClip is an early-stage MVP under active development. The core application service, SQLite history and search, Quick Picker, Library, platform adapters, and packaging flow are implemented. macOS arm64 is the primary local verification target. CI workflows are configured for Windows, macOS, and Linux, while full interactive desktop validation, packaging hardening, and release polish remain in progress.

APIs, storage formats, UI behavior, and platform support may change before version 1.0.

## Platform support

| Platform | Implementation | Validation status |
| --- | --- | --- |
| Windows | PowerShell clipboard bridge with global hotkey support through the Windows message loop. Auto-paste depends on input permissions. | Adapter and CI workflow are in place. Real interactive clipboard and paste validation is pending. |
| macOS | The production entry point uses the supervised `lumaclip-macos-pasteboard-helper` subprocess for AppKit and `NSPasteboard`. Auto-paste requires Accessibility and sends the paste action through System Events. | Primary local verification target on arm64. Distributed as a native `.dmg` containing ad-hoc signed `LumaClip.app` (no Apple Developer ID notarization) plus a paired `-app.tar.gz` update archive. TCC, Accessibility, Automation, VoiceOver, IME, and cross-app insertion still require manual acceptance. |
| Linux X11 | Native selection owner via `x11rb`, XFixes change notifications, `xclip` for full clipboard reads, `xsel` as a plain-text read fallback, and `xdotool` for foreground restore and auto-paste. | Xvfb integration test is configured in CI. Full X11 desktop validation is pending. |
| Linux Wayland | `data-control` capture and write-back through `wl-clipboard-rs` with `wl-paste` and `wl-copy` command fallbacks. Global shortcuts depend on the GlobalShortcuts portal. | Tier B support that varies by compositor. Auto-paste and foreground restore currently degrade as unavailable. Validation across GNOME, KDE, and Hyprland is pending. |

## Getting started

### Prerequisites

- Rust `1.100.1`, pinned by `rust-toolchain.toml` and installed automatically by `rustup`.
- Git.
- On macOS, install Xcode Command Line Tools.
- On Windows, PowerShell provides the clipboard bridge.
- On Linux, install the native build dependencies and desktop helper tools below.

Install the native build dependencies on Debian or Ubuntu.

```bash
sudo apt-get update
sudo apt-get install -y --no-install-recommends \
  pkg-config libfontconfig1-dev libfreetype-dev \
  libwayland-dev libxkbcommon-dev libxkbcommon-x11-dev \
  libx11-dev libxcb1-dev libxfixes-dev libxrandr-dev \
  libxi-dev libxcursor-dev
```

At runtime, X11 uses `xclip` or `xsel` for clipboard reads and `xdotool` for foreground-window restore and auto-paste. Wayland command fallbacks use `wl-clipboard`.

### Clone and build

Clone the repository and build the workspace.

```bash
git clone https://github.com/kevinjoy89/LumaClip.git
cd LumaClip
cargo build --release --workspace --all-features --locked
```

Launch the native application.

```bash
cargo run --release -p lumaclip-gpui-shell --features native-gpui --bin lumaclip-native --locked
```

### Package a release

Use the packaging script for the current platform. Archives and matching `.sha256` files are written to `dist/`.

Run the script on macOS and Linux.

```bash
LUMACLIP_VERSION=0.1.0 bash scripts/release/package.sh
```

Run the script on Windows.

```powershell
$env:LUMACLIP_VERSION = "0.1.0"
pwsh ./scripts/release/package.ps1
```

The macOS packaging flow builds a native ad-hoc signed `LumaClip.app` (with `lumaclip-native` and `lumaclip-macos-pasteboard-helper` inside `Contents/MacOS/`), wraps it in a compressed `.dmg` with an `Applications` shortcut for installation, and emits a paired `-app.tar.gz` update archive. Because builds are ad-hoc signed without Apple Developer ID notarization, first launch may require **System Settings → Privacy & Security → Open Anyway** or `xattr -dr com.apple.quarantine /Applications/LumaClip.app`. See [docs/release.md](docs/release.md) for verification, installation, uninstallation, recovery, and real-desktop test commands.

## Usage

1. Start `lumaclip-native`. The application stays resident and captures clipboard changes unless capture is paused.
2. Press the configured global shortcut to open Quick Picker. Search and select an item with the keyboard or pointer.
3. Restore an item to the clipboard. When auto-paste is enabled and supported, LumaClip restores the previous foreground window and attempts to paste. If paste fails, the restored clipboard content remains available for manual paste.
4. Open Library to browse, preview, pin, delete, and clean up history. Recent deletions can be undone during the current session.
5. Configure capture pause, ignored source applications, theme, language, and shortcuts in Settings.

## Privacy

LumaClip is local-first. It has no accounts, cloud sync, remote relay, or telemetry.

Content classified as sensitive is excluded before persistence and does not enter history files, SQLite, representation files, thumbnails, notifications, or diagnostic logs. Capture pause is not backfilled when resumed, and ignored source-application rules persist across restarts.

As with any clipboard manager, pause capture when working with highly sensitive material.

| Platform | Default data directory |
| --- | --- |
| Windows | `%LOCALAPPDATA%\LumaClip` |
| macOS | `~/Library/Application Support/LumaClip` |
| Linux | `${XDG_DATA_HOME:-$HOME/.local/share}/LumaClip` |

Uninstallers preserve history and settings by default. Explicit purge options are documented in [docs/release.md](docs/release.md).

## Architecture

LumaClip is organized as a Rust workspace with a shared application service and platform-specific adapters. The GPUI process maintains the UI projection and performs platform actions that must remain on the main thread. Background workers handle clipboard I/O, SQLite persistence and search, thumbnail generation, and paste effects. SQLite is the authoritative store for committed history.

| Crate | Responsibility |
| --- | --- |
| `clipboard-domain` | Shared clipboard and history domain types |
| `lumaclip-application` | Application service, SQLite and FTS5 history, platform adapters, and background workers |
| `lumaclip-gpui-shell` | GPUI resident shell, Quick Picker, Library, and `lumaclip-native` |
| `lumaclip-macos-accessibility` | Safe macOS Accessibility process-trust and focused-window token boundary |
| `lumaclip-windows-message-loop` | Windows message pump for hotkey workers |

See [ADR-0001](docs/adr/0001-rust-gpui-local-first.md) for the rationale behind Rust and GPUI.

## Development

Run the standard checks before submitting a change.

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --all-features --locked
```

Run the deterministic benchmark suite.

```bash
bash scripts/benchmark/run.sh
```

Real OS clipboard, hotkey, and desktop integration tests stay ignored during the default test run. Run them explicitly in an interactive desktop session as described in [docs/release.md](docs/release.md).

## Documentation

| Document | Contents |
| --- | --- |
| [Platform capabilities and degradation](docs/platform-capabilities.md) | Capability matrix, permission requirements, and fallback behavior |
| [Release and recovery guide](docs/release.md) | Build, packaging, installation, uninstallation, recovery, and desktop tests |
| [Performance benchmark method](docs/performance-benchmark.md) | Benchmark scope, metric definitions, and measurements |
| [UI/UX specification](docs/ui-ux-spec.md) | Interaction flows, visual guidance, and accessibility requirements |
| [Rust and GPUI architecture decision](docs/adr/0001-rust-gpui-local-first.md) | Technical direction, local-first boundaries, and trade-offs |
| [GPUI and Tauri architecture comparison](docs/architecture-comparison-gpui-tauri.md) | Architecture comparison and evaluation criteria |
| [Domain glossary](GLOSSARY.md) | Product terminology and canonical definitions |

## Contributing

Issues and pull requests are welcome. For substantial changes, open an issue first to discuss the design and platform impact. Add tests for behavior changes and follow the capability and privacy contracts in the documentation.

Before opening a pull request, run the checks in the Development section.

## License

Licensed under the [MIT License](LICENSE).
