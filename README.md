# xdg-desktop-portal-knave

[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)

**Source:** [knave-de/xdg-desktop-portal-knave](https://github.com/knave-de/xdg-desktop-portal-knave)

`xdg-desktop-portal-knave` is Knave Desktop's portal backend, based on
[xdg-desktop-portal-generic](https://github.com/lamco-admin/xdg-desktop-portal-generic).
It provides the XDG Desktop Portal backend services needed by sandboxed and
other desktop applications in a Wayland session.

Knave integrates monitor screenshots and screen, window and workspace sharing with Villain's standard
`ext-image-copy-capture-v1` protocol and Knave Shell's own Rust/wgpu UI toolkit.
The Settings portal reads Knave’s built-in, system, and user configuration
layers. It also serves the GTK titlebar button layout chosen by
`[session] window_controls`; GTK4 and sandboxed apps follow changes live,
while unsandboxed GTK3 apps read it from dconf at startup. The backend
pins the private picker and capture contracts to immutable Git revisions. Install a matching Knave Shell binary for native consent. Consent starts with no selected source; previews,
explicit confirmation, cancellation, and a Stop sharing control belong to Shell.

The backend connects to the compositor as a standalone Wayland client and uses
standard Wayland protocols. This keeps portal implementation separate from
Villain, Knave's compositor, unless a documented protocol change requires
compositor support.

The root package starts the Knave release series at `0.0.1`. The separately
published `lamco-data-control` workspace crate retains its own identity and
version.

## Supported Portals

| Portal Interface | Version | Primary Protocol | Fallback |
|------------------|---------|------------------|----------|
| `ScreenCast` | v6 | ext-image-copy-capture-v1 (screen, window, workspaces) | wlr-screencopy-v1 |
| `Settings` | v2 | Knave appearance and active theme | Environment / GTK_THEME |
| `Screenshot` | v2 | Interactive monitor capture to PNG | -- |
| `GlobalShortcuts` | v2 | Villain desktop shortcut registry | -- |
| `Background` | v2 | Shell consent dialog and compositor window state | Autostart is unavailable |

Applications register through the standard XDG GlobalShortcuts portal. Knave
binds requested preferred triggers when they do not collide with compositor
bindings and emits both activation and deactivation signals. Shortcut sessions
release their bindings when closed. ConfigureShortcuts opens a Knave Shell dialog
where users can select an action and assign a key chord; conflicting keys are
rejected without replacing the current binding.

Background requests show a Knave Shell consent dialog with deny, allow, and
allow-once choices. `GetAppState` reports allowed apps without open windows as
background, apps with windows as running, and focused apps as active. State for
apps with no windows is known only after an allow decision in the current portal
backend process; without a process-liveness source, such entries remain cached
until denied or the backend restarts. The deprecated `EnableAutostart` method
returns false.

The shipped descriptor advertises these five interfaces. RemoteDesktop,
InputCapture, Clipboard, cursor metadata and native color picking
are not part of the supported Knave integration. PickColor returns NotSupported.
The backend claims its D-Bus name and serves Settings, Email, Background and
GlobalShortcuts before connecting to Wayland or PipeWire. Capture interfaces
attach when both are ready. After a disconnect, capture sessions close and
the backend retries with exponential backoff from 250 ms to 8 s. Existing
shares must be started again. Changes to the activation environment (such as
a new WAYLAND_DISPLAY name) still require restarting the backend.

Protocols are auto-detected at startup. The best available protocol is selected
automatically with ext- protocols preferred over wlr- equivalents.

## Dependencies

Build dependencies:

- Rust >= 1.89
- `libpipewire-0.3-dev`
- `libspa-0.2-dev`
- `libwayland-dev`
- `libxkbcommon-dev`
- `libclang-dev`

Runtime:

- A Wayland compositor with ext- or wlr- protocol support
- PipeWire (for ScreenCast)
- `xdg-desktop-portal` (the frontend daemon)

### Distro-Specific Packages

**Debian/Ubuntu:**

```sh
sudo apt install libpipewire-0.3-dev libspa-0.2-dev libwayland-dev \
    libxkbcommon-dev libclang-dev
```

**Fedora:**

```sh
sudo dnf install pipewire-devel wayland-devel libxkbcommon-devel clang-devel
```

**Arch:**

```sh
sudo pacman -S pipewire wayland libxkbcommon clang
```

## Building

```sh
cargo build --release
```

Or use the Makefile:

```sh
make build
```

## Installation

Install matching Villain, Knave, and Knave Shell binaries first using their
`scripts/install.sh --user` commands. Then run:

```sh
./scripts/install.py --user
```

| File | User-local location |
|------|---------------------|
| Binary | `~/.local/libexec/xdg-desktop-portal-knave` |
| Descriptor | `~/.local/share/xdg-desktop-portal/portals/knave.portal` |
| Routing defaults | `~/.local/share/xdg-desktop-portal/knave-portals.conf` |
| D-Bus activation | `~/.local/share/dbus-1/services/org.freedesktop.impl.portal.desktop.knave.service` |
| User unit | `$XDG_CONFIG_HOME/systemd/user/xdg-desktop-portal-knave.service` (normally `~/.config`) |

The installer generates absolute executable paths, reloads user units and D-Bus
service discovery without restarting the bus or desktop services, and does
not enable a global startup service. Existing user routing overrides are preserved.
Use `--prefix PATH --destdir STAGE` for packaging; generated paths refer to PATH,
not STAGE. Uninstall with `./scripts/install.py --user --uninstall`.

### Installing from a release tarball

Releases ship a prebuilt `x86_64` Linux bundle, so no Rust toolchain is needed.
Download `xdg-desktop-portal-knave-<tag>-linux-x86_64.tar.gz` and `SHA256SUMS.txt`
from the GitHub release, then:

```sh
sha256sum -c --ignore-missing SHA256SUMS.txt
tar -xzf xdg-desktop-portal-knave-<tag>-linux-x86_64.tar.gz
cd xdg-desktop-portal-knave-<tag>-linux-x86_64
./install.sh --user          # or: PREFIX=/usr/local ./install.sh --system
./install.sh --user --uninstall
```

`--user` (the default) installs to the same locations as the table above.
`--system` installs below `$PREFIX` (default `/usr/local`), puts the unit in
`$PREFIX/lib/systemd/user`, and uses `sudo` only if the destination is not
writable. `install.sh` never builds anything; after a user install or uninstall
it reloads the user systemd manager and D-Bus service discovery when reachable
and otherwise prints a warning (`--no-reload` skips this). The bundle's
`BUILDINFO` holds `name`, `version`, `tag`, `commit`, `knave_core` (the
`knave-de/knave` revision it was built against; install matching component
releases only), `knave_ui`, `target`, `distro` and `distro_version` as
`key=value` lines. `--uninstall` needs only `install.sh` and `BUILDINFO`, and
unknown flags exit with status 2. The bundle links against system
`libpipewire` and `libxkbcommon`, so install their runtime packages first.

## Running

A direct Knave session exports `XDG_CURRENT_DESKTOP=Knave:Villain`, its Wayland
socket, and the resolved Shell binary to D-Bus/systemd activation. Its local share
directory precedes system data directories. Nested Winit sessions leave host
activation untouched. Start a new direct Knave session after installing; do not
restart the host desktop's portals to test a nested compositor.

Knave defaults route Settings, ScreenCast and Screenshot here, with `gtk` for
remaining dialogs (requires `xdg-desktop-portal-gtk`). File dialogs route to
`knavefiles` (Knave Files) first and fall back to `gtk` when it is not
installed. An optional user override is
`~/.config/xdg-desktop-portal/knave-portals.conf`:

```ini
[preferred]
default=gtk
org.freedesktop.impl.portal.ScreenCast=knave
org.freedesktop.impl.portal.Settings=knave
org.freedesktop.impl.portal.Screenshot=knave
org.freedesktop.impl.portal.GlobalShortcuts=knave
org.freedesktop.impl.portal.Background=knave
org.freedesktop.impl.portal.FileChooser=knavefiles;gtk
```

To opt out of Knave Files for file dialogs, replace its FileChooser entry with
`org.freedesktop.impl.portal.FileChooser=gtk` (or `none`).

### Automatic Activation

When correctly installed, `xdg-desktop-portal` will automatically activate
`xdg-desktop-portal-knave` via D-Bus when an application requests a portal
that is configured to use this backend.

The executable, D-Bus name, and portal backend ID use the `knave` identity.
Existing `XDP_GENERIC_*` environment variables remain accepted as deprecated
fallbacks; a corresponding `XDP_KNAVE_*` variable takes precedence when both
are set.

### Manual Startup

For development and testing, you can start it directly:

```sh
RUST_LOG=xdg_desktop_portal_knave=debug xdg-desktop-portal-knave
```

## Configuration

Canonical preferences live in `~/.config/knave/config.toml` (honoring
`XDG_CONFIG_HOME`), merged over the system layers in `$XDG_CONFIG_DIRS`. The
Settings portal mirrors Knave's effective appearance rather than keeping its
own theme settings:

- `color-scheme` follows `[appearance.theme] mode`; `system` resolves to dark,
  as on every Knave surface, so applications see 1 (dark) or 2 (light).
- `contrast` follows `[appearance.theme] contrast`.
- `accent-color` is the active theme's `--accent` (or `--primary`) from
  `$XDG_DATA_HOME/knave/themes/<theme>/<dark|light>.css`, falling back to the
  bundled Knave accent for the mode (`#60CBED` dark, `#007A9C` light).

The remaining `[portal]` options are:

```toml
[portal]
enabled = true
reduced_motion = false
```

Changes to the user or system configuration and to the active theme CSS emit
SettingChanged through inotify; invalid configuration edits retain the last
valid settings. `enabled` applies on session startup. Explicit environment
overrides take precedence over the configuration.

Settings use the `XDP_KNAVE_*` prefix. For migration, the former
`XDP_GENERIC_*` names are accepted when the matching Knave-prefixed setting is
unset; Knave-prefixed values take precedence.

### Appearance Settings

| Variable | Values | Default | Description |
|----------|--------|---------|-------------|
| `XDP_KNAVE_COLOR_SCHEME` | `0` / `1` / `2` | Knave theme mode | Color scheme: 0 = no preference, 1 = dark, 2 = light |
| `XDP_KNAVE_ACCENT_COLOR` | `r,g,b` floats | Active theme accent | Accent color as comma-separated RGB floats (0.0-1.0) |
| `XDP_KNAVE_CONTRAST` | `0` / `1` | Knave theme contrast | High contrast mode: 0 = normal, 1 = high |
| `XDP_KNAVE_REDUCED_MOTION` | `0` / `1` | `[portal] reduced_motion` | Reduced motion: 0 = normal, 1 = reduced |

### Inherited input options (not advertised by Knave)

| Variable | Values | Default | Description |
|----------|--------|---------|-------------|
| `XDP_KNAVE_INPUT_PROTOCOL` | `eis` / `wlr` | `eis` | Force a specific input injection protocol |
| `XDP_KNAVE_INPUT_NO_FALLBACK` | `1` | unset | Disable automatic fallback to the other input protocol |
| `XDP_KNAVE_EIS_SOCKET` | path | auto | Custom EIS socket path |

### External Tools

| Variable | Value | Description |
|----------|-------|-------------|
| `XDP_KNAVE_SOURCE_PICKER` | path to executable | External tool for ScreenCast source selection UI |
| `XDP_KNAVE_SHELL_BINARY` | absolute executable path | Native picker and sharing control binary |

#### Picker protocol

The native command is `knave --internal shell portal-picker`. It reads one JSON request on
stdin and returns one JSON reply on stdout. The `knave-portal-api` crate defines
and validates this private contract. Requests are limited to 64 sources and 2 MiB,
replies to 4 KiB, with one consent dialog at a time and a 120-second consent deadline. Sharing controls live until session close.

Native sharing offers Screen, Window and Workspaces tabs when supported and
permitted by the application. A single screen/window card starts sharing directly.
Choose any workspace set and confirm once: allowed workspaces follow your desktop;
excluded workspaces freeze the last allowed frame. Before the first allowed frame,
the stream is black. Workspace capture excludes shell layers and overview panes.
Window capture follows only the selected window, including when covered or on
another workspace. Resizing fits it inside the initial canvas; closing it ends
sharing. If its dimensions change between preview and startup, sharing closes;
select it again. Multi-monitor selection is out of scope. Deploy the matching Villain,
Shell and portal; see Knave ADR 0007.

`XDP_KNAVE_SOURCE_PICKER` (or deprecated `XDP_GENERIC_SOURCE_PICKER`) retains the
legacy tab-separated monitor input and output-name reply for development. Empty
output cancels; failed tools and unknown names never approve a source. This override
does not replace the native active-sharing control.

## Verification

`cargo test --all-features`, strict Clippy, and docs build validate the backend.
`examples/knave_smoke.rs` is an isolated-session integration client: `capture`
checks raw ext capture; `frontend` checks an interactive screenshot and ten real
video buffers through the frontend's restricted PipeWire fd, then closes the session.
Never run an automatic-selection fixture on the normal user session. Build debug binaries/examples in the matching siblings, then run
`python3 scripts/smoke.py` for settings updates, request cancellation, repeated
frontend sessions and resource snapshots. `--render` captures the native dialog;
`--native` requires manual source selection. `--release` uses release builds.
Native clicks, direct-TTY login, OBS/browser and sandbox apps need separate checks.
For a direct ScreenCast UI check on a private bus, run the `knave_smoke share`
example mode: it skips the unrelated screenshot request, consumes ten video frames,
and waits for Stop sharing to close the session. Source approval must be performed
through the native UI; do not use an automatic-selection override on a user session.
For a manual check, set `KNAVE_SMOKE_CLOSE_TIMEOUT=300` to allow five minutes for
Stop sharing (default 10 seconds; valid range 1–600).
For repeatable native tests, attach private services to a fresh desktop-harness
run (from this repository). Keep the fixture running in a separate terminal:

```sh
run=../knave/build/desktop-harness/share-001
python3 ../knave/scripts/desktop-harness.py --run "$run" start --display 104 --vnc-port 6004
python3 scripts/sharing-fixture.py --run "$run" --installed
```

In another terminal, reuse its environment for the real client or OBS:

```sh
run=../knave/build/desktop-harness/share-001
python3 scripts/sharing-fixture.py --run "$run" --exec env KNAVE_SMOKE_SOURCE_TYPES=3 KNAVE_SMOKE_CLOSE_TIMEOUT=300 target/release/examples/knave_smoke share
# Or: --exec obs --multi --disable-updater
```

`--installed` tests the installed backend and Shell; omit it for release workspace
binaries. The compositor comes from the harness manifest. The fixture owns its
private D-Bus, PipeWire and WirePlumber process groups, cleans them on exit, and
never restarts host services. Use a new run directory each time. The harness's
click, screenshot and record commands and VNC handoff work on this same desktop.
Stop the fixture before stopping the harness. The smoke consumer can save bounded
raw samples with `KNAVE_SMOKE_CAPTURE_SECONDS=15` and `KNAVE_SMOKE_FRAME_DIR=PATH`;
`KNAVE_SMOKE_SOURCE_TYPES` accepts 1 (screen/workspaces), 2 (window), or 3 (both).
`knave_workspace_probe 0` and `knave_workspace_probe 1024` check invalid masks only
on this private fixture; the compositor must remain responsive afterward.

See [the validation record](docs/knave-validation.md) for measured results and limits.

## Compositor Compatibility

The inherited implementation is designed for compositors that do not ship
their own portal backend and expose the required standard protocols. Its
protocols are detected at runtime; the capabilities available depend on the
compositor and installed PipeWire/portal services.

Nested Villain raw capture, frontend screenshot and PipeWire delivery are exercised
by the isolated smoke script. Direct-TTY, multiple physical monitors and sandbox
application behavior remain separate live checks. `UseIn` retains legacy frontend
compatibility; current frontends select the shipped Knave routing defaults.

## Architecture

Three execution roles (Tokio uses two async worker threads):

```
+--------------------+     mpsc channels     +----------------------+
| Tokio async runtime| <------------------> | Wayland event loop    |
| (main thread)      |                      | (dedicated thread)    |
|                    |                      |                      |
| - D-Bus service    |  Arc<Mutex<>> state  | - Protocol dispatch   |
| - Session mgmt     | <------------------> | - Frame capture       |
| - Portal logic     |                      | - Clipboard events    |
+--------------------+                      +----------------------+
        |                                            |
        |  PipeWire node IDs                        |  SHM buffers
        v                                            v
+--------------------+
| PipeWire thread    |
| - Stream mgmt     |
| - Buffer delivery  |
+--------------------+
```

1. **Tokio async runtime** (main) -- D-Bus service, session management, portal
   interface logic
2. **Wayland event loop** (dedicated thread) -- Wayland protocol dispatch,
   frame capture, clipboard data control
3. **PipeWire thread** -- Stream creation and management, SHM buffer delivery
   to consuming applications

Communication between threads uses `mpsc` channels for commands and
`Arc<Mutex<>>` for shared state.

## Debugging

Enable debug logging:

```sh
RUST_LOG=xdg_desktop_portal_knave=debug xdg-desktop-portal-knave
```

For trace-level output including protocol messages:

```sh
RUST_LOG=xdg_desktop_portal_knave=trace xdg-desktop-portal-knave
```

### Useful Tools

- **`dbus-monitor`** -- Watch portal D-Bus requests:
  ```sh
  dbus-monitor --session "interface='org.freedesktop.impl.portal.ScreenCast'"
  ```
- **`busctl`** -- Inspect the D-Bus service:
  ```sh
  busctl --user introspect org.freedesktop.impl.portal.desktop.knave /
  ```
- **[portal-test](https://github.com/matthiasclasen/portal-test)** -- Flatpak
  app for testing portal implementations
- **`pw-top`** -- Monitor active PipeWire streams during screen capture
- **`wayland-info`** -- List compositor globals and verify protocol support

### Checking Protocol Support

To verify which protocols your compositor supports:

```sh
wayland-info | grep -E '(ext_image_copy_capture|zwlr_screencopy|ext_data_control|zwlr_data_control|wlr_virtual_pointer|zwp_virtual_keyboard)'
```

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for development setup, testing, and
contribution guidelines.

## License

Licensed under either of:

- MIT License ([LICENSE-MIT](LICENSE-MIT))
- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))

at your option.

The coordinated Knave build ships one `knave` executable. Native consent,
background-permission, and shortcut-assignment UI processes use its private
`--internal shell` modes. `XDP_KNAVE_SHELL_BINARY` selects that executable for
isolated builds; its default is `~/.local/bin/knave`. Internal desktop messages
are coordinated-build implementation details, not a public desktop API. The
backend's standard XDG portal D-Bus interfaces are unchanged. Deploy or roll
back this backend and the matching Knave build together.

For isolated smoke checks against a worktree, pass
`scripts/smoke.py --knave /absolute/worktree/target/debug/knave`.

The backend is distributed as a service executable, not a crates.io package.
Its private Knave dependencies stay pinned together; CI verifies the release
workspace build rather than rewriting those dependencies for crates.io.

For worktree sharing checks, `scripts/sharing-fixture.py --run RUN` selects the
Knave executable from the harness manifest and the backend from this checkout.
Use `--knave /absolute/path/to/knave` to select it explicitly.

### Startup recovery check

Run `python3 scripts/check-startup.py target/debug/xdg-desktop-portal-knave`
after building. This uses a private session bus and runtime directory. Add
`--wayland /absolute/path/to/test-socket` for an isolated test compositor to
verify two PipeWire start/stop cycles without changing the D-Bus owner.
