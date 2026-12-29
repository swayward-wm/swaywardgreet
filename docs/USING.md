# Using swaywardgreet

[Back to the README](../README.md).

Packages install this guide at `/usr/share/doc/swaywardgreet/docs/USING.md`; the binary tarball
has `docs/USING.md` beside its README.

## Install

Prebuilt x86_64 packages are on the [release page](https://github.com/swayward-wm/swaywardgreet/releases):

| File | For |
|---|---|
| `swaywardgreet_VERSION_amd64.deb` | Ubuntu 24.04 |
| `swaywardgreet-VERSION-fedora44-x86_64.rpm` | Fedora 44 |
| `swaywardgreet-VERSION-fedora45-x86_64.rpm` | Fedora 45 |
| `swaywardgreet-VERSION-arch-x86_64.pkg.tar.zst` | Arch |
| `swaywardgreet-VERSION-ubuntu24.04-x86_64.tar.gz` | prebuilt binaries, with a `.sha256` |
| `swaywardgreet-VERSION-vendored-dependencies.tar.xz` | the Rust dependencies, for building offline |

The release workflow installs and verifies the Ubuntu package on a fresh Ubuntu 24.04 runner and
the Fedora and Arch packages in clean containers before drafting the release (`swaywardgreet --version`,
`swaywardgreet validate` on the shipped examples, `/usr/libexec/swaywardgreet-session`, the man page
and shell completions). The tarball is an Ubuntu 24.04 build, not a generic Linux build; see its
`RUNTIME.txt` for the runtime libraries.

```sh
sudo dnf install ./swaywardgreet-VERSION-fedora44-x86_64.rpm       # Fedora 44
sudo dnf install ./swaywardgreet-VERSION-fedora45-x86_64.rpm       # Fedora 45
sudo pacman -U swaywardgreet-VERSION-arch-x86_64.pkg.tar.zst       # Arch
sudo apt install ./swaywardgreet_VERSION_amd64.deb                 # Ubuntu 24.04
```

All packages install `/usr/bin/swaywardgreet`, `/usr/libexec/swaywardgreet-session`,
`swaywardgreet(1)` (`man swaywardgreet`), bash/zsh/fish completions, and the examples under
`/usr/share/doc/swaywardgreet/examples`.

### Building from source and Nix

To build locally:

- **Cargo:** `cargo build --release` (needs cairo, pango, EGL, libxkbcommon and wayland
  development files; `scdoc` builds the man page from `docs/swaywardgreet.1.scd`). You can also
  build distro packages locally with `contrib/PKGBUILD` (`SWAYWARDGREET_LOCAL=1 makepkg -si`),
  `swaywardgreet.spec.rpkg` (`rpkg local`), or `contrib/build-deb VERSION`.
- **Nix:** `nix build` (or `nix profile add github:swayward-wm/swaywardgreet#swaywardgreet`). On
  NixOS, follow your system's `nixpkgs` on the flake input so `swaywardgreet` links against the
  same `glibc` as `/run/opengl-driver`. The flake installs the binary, completions, man page,
  `$out/libexec/swaywardgreet-session`, and examples under `share/doc/swaywardgreet/`.

### Set up with greetd and swayward

1. Find your greetd user. The examples and this guide call it `greeter`, but the name depends on the distro's greetd package:

   | Distro | User |
   |---|---|
   | Arch, NixOS | `greeter` |
   | Fedora | `greetd` |
   | Debian, Ubuntu | `_greetd` |

   ```sh
   getent passwd greeter greetd _greetd    # prints the one that exists
   ```

   If yours is not `greeter`, change it in the files you install in the next step: `user` in `greetd-config.toml`, the owner and group in `swaywardgreet.tmpfiles.conf`, and `subject.user` in `50-swaywardgreet-power.rules`.

2. Copy the example config files from `/usr/share/doc/swaywardgreet/examples/` (or [`examples/`](../examples/) in a source checkout):

   | Example | Install as |
   |---|---|
   | `config.kdl` | `/etc/swaywardgreet/config.kdl` |
   | `swayward.kdl` | `/etc/swaywardgreet/swayward.kdl` (locked-down compositor config) |
   | `shared-look.kdl` | `/etc/swayward/shared-look.kdl` |
   | `greetd-config.toml` | `/etc/greetd/config.toml` |
   | `50-swaywardgreet-power.rules` | `/etc/polkit-1/rules.d/50-swaywardgreet-power.rules` |
   | `swaywardgreet.tmpfiles.conf` | `/usr/lib/tmpfiles.d/swaywardgreet.conf` |

   (If you built with Cargo instead of installing a package, also install `contrib/swaywardgreet-session` as `/usr/libexec/swaywardgreet-session` with mode 755.)

   `examples/config.kdl` includes `shared-look.kdl` by a relative path so it validates in the source tree. After copying it to `/etc/swaywardgreet/`, point the include at the installed file:

   ```sh
   sed -i 's|^include "shared-look.kdl"|include "/etc/swayward/shared-look.kdl"|' /etc/swaywardgreet/config.kdl
   ```

3. Create the state directory: `systemd-tmpfiles --create swaywardgreet.conf`. It holds `state.kdl` (last user and session), is `0700` and owned by the greetd user, and the greeter still works if it is unwritable.
4. Check the config as the `greeter` user would read it, then restart greetd:

   ```sh
   swaywardgreet validate -c /etc/swaywardgreet/config.kdl
   systemctl restart greetd
   ```

greetd runs `swayward -c /etc/swaywardgreet/swayward.kdl` as `greeter` on VT 1. That compositor config has no desktop keybindings (no terminal, launcher, screenshot, workspace or window binds). It keeps keyboard-layout switching (`Ctrl+Alt+Space`), and VT switching (`Ctrl+Alt+F1..F12`) stays available. It starts `swaywardgreet-session`, which runs `swaywardgreet` (extra arguments and `$SWAYWARDGREET_ARGS` pass through):

- exit 0, login succeeded: the compositor quits at once (`swaywardmsg exit`);
- non-zero, crash: the failure goes to stderr and syslog, and the wrapper sleeps 2 s before quitting the compositor, so greetd does not restart in a tight modeset loop.

Other compositors: the compositor must exit after login, or greetd's session and the greeter's compositor run side by side.

- `cage`: `command = "cage -s -- swaywardgreet"`. cage quits when its client exits, so no wrapper is needed.
- `sway` or `niri`: start `/usr/libexec/swaywardgreet-session` from the compositor's startup (`exec` in sway, `spawn-at-startup` in niri), or run `swaywardgreet; swaymsg exit` (niri: `niri msg action quit --skip-confirmation`). The wrapper also adds the crash backoff. Lock down their default keybindings as [`examples/swayward.kdl`](../examples/swayward.kdl) does.

The `greeter` user must be able to read the config, every included file and any wallpaper. Keep them under `/etc/swayward/`, not in a `0700` home directory, and use absolute paths: `~` expands to the greeter's home. `validate` warns about unreadable files.

## Configuration

Config: `/etc/swaywardgreet/config.kdl` (`-c`, or `SWAYWARDGREET_CONFIG`). A missing file gives the built-in look. A file that fails to parse also falls back to it, with the error in a banner, so you can still log in and fix it.

Root nodes: `general`, `user`, `session`, `custom-session`, `power`, `bindings`, `user-selector`, `session-selector`, `animations`, and the shared widgets `background`, `label`, `shape`, `image`, `ring-indicator`, `input-field`. See [`examples/config.kdl`](../examples/config.kdl), which lists every setting.

### Shared theme

`include` pulls in another KDL file; widgets append in file order and singleton sections merge field by field, later values winning. Put the look both programs share in `/etc/swayward/shared-look.kdl` ([`examples/shared-look.kdl`](../examples/shared-look.kdl)) and include it from `swaywardgreet`'s config and from `swaywardlock`'s:

```kdl
include "/etc/swayward/shared-look.kdl"
```

`background { path "screenshot" }`, `cmd[...]` labels (such as `cmd[update:30000] date ...`) and `reload-cmd` are swaywardlock features: swaywardgreet warns and ignores them instead of failing, because a greeter never spawns shell commands from config.

Built-in label variables (no shell required; `$USER`, `$DISPLAY_NAME`, and `$SESSION` expand from the user and session currently selected in the greeter, not environment variables): `$TIME` (24-hour clock, as shown in the screenshot), `$TIME12` (12-hour clock), `$USER`, `$DISPLAY_NAME`, `$SESSION`, `$PROMPT`, `$FAIL`, `$ATTEMPTS`, `$LAYOUT`.

### Styling selectors, dropdowns and power buttons

`user-selector` and `session-selector` open floating dropdown menus on click / `Enter` / `Space` / `↓` (and selecting `Other…` or pressing `e` edits a manual username inline inside the user pill, keeping the ring/input-field dedicated to authentication). They accept `position`, `halign`, `valign`, `min-width`, `font`, `color`, `background`, `rounding`, `padding`, `border-color`, `border-size`, `hover-border-color`, `focus-border-color`, `chevron` (set `""` to hide), `chevron-open`, `chevron-font`, `chevron-color`, `menu-background`, `menu-border-color`, `menu-highlight`, `menu-highlight-color`, `menu-rounding`, `menu-gap`, and `menu-align` (`"left"`, `"center"`, `"right"`).

`power` accepts `position`, `actions`, `confirm`, `show-labels` (`false` shows icon glyphs; `true` shows text captions), `size <w> <h>`, `padding <x> [y]`, `gap`, `margin`, `rounding` (default: full pill), `font`, `confirm-font`, `color`, `background`, `border-color`, `border-size`, `hover-color`, `hover-background`, `focus-border-color`, `confirm-color`, `confirm-background`, `confirm-border-color`. Each action block (`suspend`, `reboot`, `reboot-to-firmware`, `poweroff`) accepts `command`, `confirm`, `icon`, `label`, `confirm-label`, and `accent`.

## Keys

| Key | Action |
|---|---|
| `Enter` | Submit the password, open/choose from the focused dropdown, confirm an inline username, or press the focused power button |
| `Tab` / `Shift+Tab` | Move focus: password, user, session, power buttons |
| `←` `→` / `↑` `↓` | Move inside an open dropdown (`↑`/`↓` + `Enter`), quick-cycle a closed pill (`←`/`→`), or move between power buttons |
| `F2` / `F3` / `F10` | Focus and cycle user / focus and cycle session / focus the power bar (`bindings { cycle-user; cycle-session; focus-power }`) |
| `e` | With the user pill focused, type a username inline inside the user pill when `allow-manual true`; `Enter` or `Tab` confirms |
| `Esc` | Close an open dropdown; otherwise cancel the login in progress, cancel inline username editing or a pending power confirm, and return to the password |

A click opens/closes the user and session dropdowns (or focuses the inline username field) and presses power buttons; the scroll wheel over a closed pill quick-cycles it.

## Power actions

`suspend`, `reboot`, `reboot-to-firmware` and `poweroff` try, in order, `systemctl --no-ask-password <verb>`, then logind over D-Bus (`busctl --system call org.freedesktop.login1 /org/freedesktop/login1 org.freedesktop.login1.Manager ...`), then `loginctl --no-ask-password <verb>` (elogind). The next candidate is tried only when the previous program is not installed (`ENOENT`); a failing command is reported, not retried. Each has a 5 s timeout; errors show in the UI instead of hanging on a missing polkit agent. `reboot-to-firmware` is hidden unless `/sys/firmware/efi` exists and logind allows it, or you set a `command` override. Choose, order and position the buttons, ask for a second press with `confirm`, or override a command (never run through a shell) in `power { }`.

Many distributions refuse these logind actions to a non-session user. Install [`examples/50-swaywardgreet-power.rules`](../examples/50-swaywardgreet-power.rules) to allow `suspend`, `reboot`, `power-off` and `set-reboot-to-firmware-setup` for `greeter`, and restart polkit.

## Command line

```
swaywardgreet [OPTIONS]
swaywardgreet validate [-c PATH]
swaywardgreet sessions [-c PATH]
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

`validate` parses the config and its includes and reports problems. `sessions` lists the Wayland sessions the greeter would offer: `.desktop` files from `session { wayland-dirs }` plus `custom-session` entries, read from `-c`/`--config` (when `wayland-dirs` is omitted, each `<dir>/wayland-sessions` from `$XDG_DATA_DIRS` is searched, followed by `/usr/local/share/wayland-sessions` and `/usr/share/wayland-sessions`). `users` lists login accounts via NSS (UID range and shell filtered) regardless of the config, including `show-users`.

## Preview

Design the screen without logging out:

```sh
swaywardgreet --preview -c examples/config.kdl
```

It opens a normal window and reloads when the config changes. Users and sessions are the real ones on this machine. Login goes to a mock greetd that rejects an empty password and the password `wrong` and accepts anything else, so you can see both outcomes. Power buttons are dry runs: no real command runs.
