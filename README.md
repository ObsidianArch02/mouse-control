# mouse-control

A macOS menu bar utility for scroll direction, unified scroll travel, and mouse side button remapping.

[Quick Start](#quick-start) | [Service Management](#service-management) | [Configuration](#configuration) | [License](LICENSE)

Requirements: macOS on Apple Silicon (`aarch64-apple-darwin`) and Accessibility permission.

## Features

- Reverse scrolling relative to the macOS scroll direction setting.
- Unified pixel scroll mode (`pixel`) that emits precise pixel events (`line_count * line_height`, default `20` points per line) to bypass per app discrete multipliers.
- Discrete fallback mode (`discrete`) that emits line unit wheel ticks and ignores inherited `line_height`.
- Continuous mode (`continuous`) for trackpad style scrolling in apps such as iPhone Mirroring.
- Side button remapping (`3` and `4`) to keyboard shortcuts or media keys.
- Per device (`device_vendor_id`, `device_product_id`) and per app (`app_bundle_id`, `app_name`) profiles resolved against the window under the cursor.
- In place `CGEvent` mutation on `kCGSessionEventTap` with no pointer acceleration intervention.

## Quick Start

Follow these steps in order to install, sign, and start `mouse-control` as a Homebrew background service in your user GUI session.

### 1. Add the Homebrew tap and install

Use Homebrew 6.0.16 or later.

```sh
brew tap ObsidianArch02/tap
brew install mouse-control
```

### 2. Create a local signing certificate (one-time) and sign

macOS binds Accessibility permission to the binary's code-signing requirement. The binary embeds `assets/Info.plist` (`CFBundleIdentifier = com.eacryo.mouse-control`), so signing with your own local Keychain certificate keeps Accessibility permission intact across future `brew upgrade` runs.

1. Open **Keychain Access**, choose **Certificate Assistant**, then choose **Create a Certificate**.
2. Set **Name** to `mouse-control-codesign`, **Identity Type** to **Self-Signed Root**, and **Certificate Type** to **Code Signing**, then create the certificate.
3. Double-click `mouse-control-codesign` in the **login** keychain, expand **Trust**, and set **Code Signing** to **Always Trust**.
4. Sign the installed binary:

```sh
mouse-control sign
```

During an upgrade, Homebrew signs the new binary if the signing identity is available. If signing fails or the identity is unavailable, unlock the login keychain and run `mouse-control sign` before you restart the service.

### 3. Start the service and grant Accessibility permission

Start the background service as your normal user (never use `sudo`):

```sh
brew services start mouse-control
```

On first launch, macOS prompts for Accessibility permission under **System Settings -> Privacy & Security -> Accessibility**. Enable **Mouse Control**, then verify the setup:

```sh
mouse-control status
```

A healthy setup reports `instance: running`, `accessibility permission: granted`, and `signature mode: certificate-bound`.

## Service Management

Manage the background lifecycle and upgrades with Homebrew:

```sh
brew services restart mouse-control
brew services stop mouse-control
brew services info mouse-control
brew upgrade mouse-control && brew services restart mouse-control
```

The Homebrew Formula starts `mouse-control run --log-stdout` with `process_type :interactive` and `keep_alive crashed: true`, writing logs to `$(brew --prefix)/var/log/mouse-control.log` and `$(brew --prefix)/var/log/mouse-control.error.log`.

## Configuration

The configuration file follows XDG precedence:

1. `--config <path>`
2. `$XDG_CONFIG_HOME/mouse-control/config.toml`
3. `~/.config/mouse-control/config.toml`

`launchd` does not load interactive shell profiles. When `XDG_CONFIG_HOME` is not exported to `launchd`, the service reads `~/.config/mouse-control/config.toml`.

A first launch with a missing configuration creates a reversed `line` profile with three lines per notch. Buttons `3` and `4` send Ctrl+Left and Ctrl+Right respectively. The bundled [example](config.toml) uses `pixel` mode, four lines and the opposite button assignments. The example below adds per-app overrides.

```toml
[logging]
level = "info"
file_path = ""

[i18n]
locale = "auto"

[mouse]
enabled = true
modifier_delay_ms = 0
max_scroll_age_ms = 25

[[mouse.profiles]]
reverse_scroll = true
scroll_mode = "pixel"
line_count = 3

[mouse.profiles.button_map]
3 = "ctrl+right"
4 = "ctrl+left"

[[mouse.profiles]]
app_bundle_id = "com.apple.ScreenContinuity"
scroll_mode = "continuous"

[[mouse.profiles]]
app_bundle_id = "com.mitchellh.ghostty"
scroll_mode = "pixel"
line_count = 1

[[mouse.profiles]]
app_bundle_id = "com.apple.Notes"
line_count = 2
line_height = 24
```

### Scroll modes

- `pixel`: emits `kCGScrollEventUnitPixel` (`line_count * line_height`, default `line_height = 20`).
- `discrete`: emits `kCGScrollEventUnitLine` (`line_count` ticks, ignoring inherited `line_height`).
- `continuous`: emits continuous pixel deltas from the raw event with optional reversal.
- `line`: legacy mode (`kCGScrollEventUnitPixel` when `line_height` is set, `kCGScrollEventUnitLine` when absent).
- `default`: passes raw wheel deltas through with optional reversal.

Existing continuous input passes through untouched. Each fresh discrete event is processed independently, including rapid reversals and consecutive events from different devices. Raw mode preserves the line, point and fixed-point values on both axes, apart from the optional sign change.

### Timing and profile selection

- `mouse.max_scroll_age_ms` sets the age limit for queued discrete input. It defaults to 25 ms and accepts 0 through 9999. Use 0 to disable age filtering. Missing or implausible timestamps are ignored.
- `mouse.modifier_delay_ms` sets the wait between pressing new modifiers and sending the main key. The default is 0 ms. If an application misses a shortcut, try the previous 50 ms delay. The allowed range is 0 through 100.
- Profiles apply in order of specificity. Global rules come first, then device-only or app-only rules, then rules matching both. Within a tier, later entries override earlier ones field by field. Button mappings merge per button.
- Both wheel and button rules use the window under the pointer when available, with the active app as a fallback. Window snapshots refresh in the background during use. This selects a mapping. macOS still delivers shortcuts according to keyboard focus.
- Held buttons are tracked by sender and button number. A release uses the original press even after a mapping changes. The worker reserves capacity for releases within its 128 queued transitions. When full, new clicks pass through with their native behavior.
- Only side buttons `3` and `4` can be mapped. The legacy `pointer.disable_acceleration` setting is accepted for compatibility and has no effect on system acceleration.

### Validation and reload

Check a file without starting the menu bar app using `mouse-control status --config ./config.toml`. Invalid files produce a diagnostic and exit code 1. A missing file is reported separately and left untouched by `status`.

Back up custom configurations before migrating. Unknown fields, unsupported button numbers, empty files and invalid values are rejected. At startup an unreadable or invalid configuration leaves interception disabled. A failed reload keeps the last working rules, language and log destination. To enable interception by reloading while disabled, include `enabled = true` in `[mouse]`. An explicit file log destination must be writable on reload.

The menu toggle validates the disk copy, saves `mouse.enabled` by atomic replacement and adopts its mouse settings. On the first change it attempts to preserve the previous version as `.config.toml.mouse-control.bak` beside the resolved target. Existing backups are never replaced. When saving fails, disabling still takes effect for the current session. Enabling requires a successful save.

## CLI, Signals, and Menu

Subcommands:

- `mouse-control [run] [--config <path>] [--log-stdout]`: run in the foreground with the menu bar icon.
- `mouse-control status [--config <path>]`: print binary, config, instance lock, Accessibility permission, Homebrew LaunchAgent, and signing state.
- `mouse-control sign [--identity <name>]`: sign the binary with a local Keychain code-signing certificate (default `mouse-control-codesign` or `MOUSE_CONTROL_CODESIGN_IDENTITY`).
- `mouse-control --version`: print the version.

Runtime signals and menu actions:

- `SIGTERM` and `SIGINT`: release held side buttons, stop the event tap, and exit cleanly.
- `SIGHUP`: reload the configuration file and clear resolution caches.
- Enable Mouse Control: toggle the event tap at runtime and persist `mouse.enabled`.
- Reload Config: reload the active configuration file and clear resolution caches.
- Quit: release held side button keys, stop the event tap, and exit.

## Build from Source

Run the checks on macOS without opening the menu bar app or posting keyboard or mouse input.

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo test --locked --release
cargo build --release --locked
./target/release/mouse-control status --config ./config.toml
```

Launch the menu bar app separately with `./target/release/mouse-control run`. Real device hot-plugging and app-specific shortcuts require testing on a desktop with Accessibility permission.

## License

See [LICENSE](LICENSE).
