# swaywardgreet

**A GPU-rendered [greetd](https://sr.ht/~kennylevinsen/greetd/) greeter for the swayward-wm family, configured in KDL.**

swaywardgreet draws the login screen with the same renderer, shaders, animations and KDL vocabulary as [swaywardlock](https://github.com/swayward-wm/swaywardlock) (shared through the `swayward-ui` crate), so the login screen and the lock screen look alike. It is keyboard-first: the last user and session are pre-selected, so you can type your password as soon as it appears.

It speaks greetd's IPC on `$GREETD_SOCK`; greetd owns PAM. There is no setuid code, and no shell command from the config runs before login. It needs a compositor with `wlr-layer-shell-v1` (or `xdg-shell`): a locked-down swayward session, sway, niri or cage. Wayland sessions only.

**Status: beta.**

## Install

Build with Nix (`nix build`) or Cargo (`cargo build --release`; needs cairo, pango, EGL, libxkbcommon and wayland development files). The Nix package installs the binary, completions, the man page, `$out/libexec/swaywardgreet-session` and the examples under `share/doc/swaywardgreet/`.

### Set up with greetd and swayward

1. Create the files (examples are in `examples/`):

   | Example | Install as |
   |---|---|
   | `config.kdl` | `/etc/swaywardgreet/config.kdl` |
   | `swayward.kdl` | `/etc/swaywardgreet/swayward.kdl` (locked-down compositor config) |
   | `shared-look.kdl` | `/etc/swayward/shared-look.kdl` |
   | `contrib/swaywardgreet-session` | `/usr/libexec/swaywardgreet-session` (mode 755) |
   | `greetd-config.toml` | `/etc/greetd/config.toml` |
   | `50-swaywardgreet-power.rules` | `/etc/polkit-1/rules.d/50-swaywardgreet-power.rules` |
   | `swaywardgreet.tmpfiles.conf` | `/usr/lib/tmpfiles.d/swaywardgreet.conf` |

   `examples/config.kdl` includes `shared-look.kdl` by a relative path so it validates in the source tree. After copying it to `/etc/swaywardgreet/`, point the include at the installed file:

   ```
   sed -i 's|^include "shared-look.kdl"|include "/etc/swayward/shared-look.kdl"|' /etc/swaywardgreet/config.kdl
   ```

2. Create the state directory: `systemd-tmpfiles --create swaywardgreet.conf`. It holds `state.kdl` (last user and session), is `0700 greeter:greeter`, and the greeter still works if it is unwritable.
3. Check the config as the `greeter` user would read it, then restart greetd:

   ```
   swaywardgreet validate -c /etc/swaywardgreet/config.kdl
   systemctl restart greetd
   ```

greetd runs `swayward -c /etc/swaywardgreet/swayward.kdl` as `greeter` on VT 1. That compositor config has no desktop keybindings (no terminal, launcher, screenshot, workspace or window binds). It keeps keyboard-layout switching (`Ctrl+Alt+Space`), and VT switching (`Ctrl+Alt+F1..F12`) stays available. It starts `swaywardgreet-session`, which runs `swaywardgreet` (extra arguments and `$SWAYWARDGREET_ARGS` pass through):

- exit 0, login succeeded: the compositor quits at once (`swayward msg action quit --skip-confirmation`, falling back to `swaymsg exit`);
- non-zero, crash: the failure goes to stderr and syslog, and the wrapper sleeps 2 s before quitting the compositor, so greetd does not restart in a tight modeset loop.

Other compositors: the compositor must exit after login, or greetd's session and the greeter's compositor run side by side.

- `cage`: `command = "cage -s -- swaywardgreet"`. cage quits when its client exits, so no wrapper is needed.
- `sway` or `niri`: start `/usr/libexec/swaywardgreet-session` from the compositor's startup (`exec` in sway, `spawn-at-startup` in niri), or run `swaywardgreet; swaymsg exit` (niri: `niri msg action quit --skip-confirmation`). The wrapper also adds the crash backoff. Lock down their default keybindings as `examples/swayward.kdl` does.

The `greeter` user must be able to read the config, every included file and any wallpaper. Keep them under `/etc/swayward/`, not in a `0700` home directory, and use absolute paths: `~` expands to the greeter's home. `validate` warns about unreadable files.

## Configuration

Config: `/etc/swaywardgreet/config.kdl` (`-c`, or `SWAYWARDGREET_CONFIG`). A missing file gives the built-in look. A file that fails to parse also falls back to it, with the error in a banner, so you can still log in and fix it.

Root nodes: `general`, `user`, `session`, `custom-session`, `power`, `bindings`, `user-selector`, `session-selector`, `animations`, and the shared widgets `background`, `label`, `shape`, `image`, `ring-indicator`, `input-field`. See [`examples/config.kdl`](examples/config.kdl), which lists every setting.

### Shared theme

`include` pulls in another KDL file; widgets append in file order and singleton sections merge field by field, later values winning. Put the look both programs share in `/etc/swayward/shared-look.kdl` ([`examples/shared-look.kdl`](examples/shared-look.kdl)) and include it from `swaywardgreet`'s config and from `swaywardlock`'s:

```kdl
include "/etc/swayward/shared-look.kdl"
```

`background { path "screenshot" }`, `cmd[...]` labels and `reload-cmd` are swaywardlock features: swaywardgreet warns and ignores them instead of failing.

Label variables: `$USER`, `$DISPLAY_NAME`, `$SESSION`, `$PROMPT`, `$FAIL`, `$ATTEMPTS`, `$LAYOUT`, `$TIME`.

## Keys

| Key | Action |
|---|---|
| `Enter` | Submit the password, or activate the focused control |
| `Tab` / `Shift+Tab` | Move focus: password, user, session, power buttons |
| `←` `→` / `↑` `↓` | Cycle the focused user or session; move between power buttons |
| `F2` / `F3` / `F10` | Cycle user / cycle session / focus the power bar (`bindings { cycle-user; cycle-session; focus-power }`) |
| `e` | Type a username (when `allow-manual true`); `Enter` confirms |
| `Esc` | Cancel the login in progress, cancel username editing or a pending power confirm, return to the password |

A click focuses or cycles the user and session pills and presses power buttons; the scroll wheel over a pill cycles it.

## Power actions

`suspend`, `reboot`, `reboot-to-firmware` and `poweroff` try, in order, `systemctl --no-ask-password <verb>`, then logind over D-Bus (`busctl --system call org.freedesktop.login1 /org/freedesktop/login1 org.freedesktop.login1.Manager ...`), then `loginctl --no-ask-password <verb>` (elogind). The next candidate is tried only when the previous program is not installed (`ENOENT`); a failing command is reported, not retried. Each has a 5 s timeout; errors show in the UI instead of hanging on a missing polkit agent. `reboot-to-firmware` is hidden unless `/sys/firmware/efi` exists and logind allows it, or you set a `command` override. Choose, order and position the buttons, ask for a second press with `confirm`, or override a command (never run through a shell) in `power { }`.

Many distributions refuse these logind actions to a non-session user. Install [`examples/50-swaywardgreet-power.rules`](examples/50-swaywardgreet-power.rules) to allow `suspend`, `reboot`, `power-off` and `set-reboot-to-firmware-setup` for `greeter`, and restart polkit.

## Command line

```
swaywardgreet [OPTIONS]
swaywardgreet validate [-c PATH]
swaywardgreet sessions
swaywardgreet users
swaywardgreet completions <SHELL>
```

| Option | Meaning |
|---|---|
| `-c`, `--config PATH` | Config file (`SWAYWARDGREET_CONFIG`; default `/etc/swaywardgreet/config.kdl`) |
| `--state-dir PATH` | Directory for `state.kdl` (default `/var/cache/swaywardgreet`) |
| `--display NAME` | Wayland display to connect to |
| `--shell layer\|xdg` | Force the surface role (default: layer-shell if offered, else xdg-shell) |
| `--preview` | Window with a mock greetd and dry-run power actions |
| `--preview-output NAME` | Output name to emulate under `--preview` |
| `--no-fade-in` | Skip the fade-in animation |
| `-v`, `--verbose` / `-q`, `--quiet` | More / less logging (`RUST_LOG` also works) |
| `-V`, `--version` / `-h`, `--help` | |

`validate` parses the config and its includes and reports problems. `sessions` lists the Wayland sessions the greeter would offer: `.desktop` files from `session { wayland-dirs }` plus `custom-session` entries, read from `-c` (a missing or broken config gives the default `/usr/share/wayland-sessions`). `users` lists login accounts via NSS (UID range and shell filtered) regardless of the config, including `show-users`.

### Preview

Design the screen without logging out:

```
swaywardgreet --preview -c examples/config.kdl
```

It opens a normal window, accepts any password for a mock user, never runs a real power command, and reloads when the config changes.

## Publishing `swayward-ui` to crates.io

`Cargo.toml` currently takes `swayward-ui` from a pinned git revision of swaywardlock, with `.cargo/config.toml` replacing that source with a local checkout during development. Once `swayward-ui` is on crates.io, `swaywardgreet` depends on it as `swayward-ui = "0.1"` and the git pin and local patch go away. crates.io rejects git dependencies, so this has to happen first:

1. In `swaywardlock/crates/swayward-ui`, point its `smithay` dependency at a published crates.io `smithay` version, not a git rev. If the renderer needs unreleased smithay, wait for a release or publish a fork under another name.
2. Check that `swayward-ui/Cargo.toml` has `description`, `license = "GPL-3.0-or-later"`, `repository`, a `README` and a `version` (`0.1.0`); build `swaywardlock` against the same smithay; run its gates.
3. `cargo publish --dry-run -p swayward-ui`, then `cargo publish -p swayward-ui`.
4. In `swaywardgreet/Cargo.toml`: set `swayward-ui = "0.1"`, and set `smithay` to the same published version and features.
5. Delete the local source replacement from `.cargo/config.toml` (and the file if empty), then `cargo update -p swayward-ui` to refresh `Cargo.lock`.
6. Run `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, and `nix build`. If `Cargo.lock` no longer holds git sources, `allowBuiltinFetchGit` in `flake.nix` is unneeded.
7. Tag and release `swaywardgreet`.

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
