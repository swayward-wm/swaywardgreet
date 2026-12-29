# swaywardgreet

**A greetd greeter for Wayland, built in Rust. swaywardlock's ring, at the login prompt.**

> The ring, before you log in.

![A glowing ring and clock over a wallpaper, with user and session pills below and a power bar in the corner, rendered by swaywardgreet](docs/screenshots/ring.webp)

A GPU-rendered login screen for [greetd](https://sr.ht/~kennylevinsen/greetd/). It draws with the same renderer, shaders, animations and KDL vocabulary as [swaywardlock](https://github.com/swayward-wm/swaywardlock), shared through the `swayward-ui` crate, so your login screen and your lock screen look alike. Put one `shared-look.kdl` in `/etc/swayward/` and include it from both.

It is keyboard-first: the last user and session are pre-selected, so you can type your password as soon as the screen appears. User and session pills, a power bar (suspend, reboot, reboot to firmware, power off) and a ring that glows and sweeps are the whole interface.

## Why it exists

greetd leaves the screen to the greeter. The usual choices are a terminal prompt (tuigreet), a GTK window (gtkgreet, regreet) or a display manager's themed screen. None of them look like your lock screen, and none of them are configured the way the rest of your swayward desktop is.

swaywardgreet is for people who want the login screen to be the lock screen's twin, configured in KDL, without a toolkit. It belongs to the [swayward](https://github.com/swayward-wm/swayward) family but runs on any compositor with `wlr-layer-shell-v1` (or `xdg-shell`): swayward, sway, niri or cage.

## What it is not

- **Not a display manager.** greetd owns sessions and PAM; swaywardgreet speaks its IPC on `$GREETD_SOCK` and nothing else. There is no setuid code, and no shell command from the config runs before login.
- **Not a lock screen.** That is [swaywardlock](https://github.com/swayward-wm/swaywardlock). Image wallpapers and built-in labels (`$TIME`, `$USER`, `$SESSION`, ...) work in both; lock-screen-only features (`screenshot` backgrounds, `cmd[...]` shell labels and `reload-cmd`) are warned about and ignored.
- **Not for X11 sessions.** Wayland sessions only.

## Install

Prebuilt `x86_64` packages are published for **Ubuntu 24.04** (APT), **Arch Linux** (Pacman), **Fedora 44/45** (Copr), **Nix / NixOS**, and as `.deb`/`.rpm`/`.pkg.tar.zst`/tarball assets on the [Releases page](https://github.com/swayward-wm/swaywardgreet/releases).

See **[docs/INSTALL.md](https://github.com/swayward-wm/swaywardgreet/blob/main/docs/INSTALL.md)** for repository setup, NixOS notes, and building from source, and [docs/USING.md](docs/USING.md) for greetd and theme setup.

## Try it

Preview your layout in a window without logging out (reloads on save, mock greetd, dry-run power buttons):

```sh
swaywardgreet --preview
# or with the shipped example:
swaywardgreet --preview -c /usr/share/doc/swaywardgreet/examples/config.kdl
```

## More

- [Install instructions (APT, Arch Pacman, Fedora Copr, Nix, source)](https://github.com/swayward-wm/swaywardgreet/blob/main/docs/INSTALL.md)
- [Installing, greetd setup, shared themes, keys, power actions and CLI](docs/USING.md)
- `man swaywardgreet`: options, keys and config nodes
- [`examples/config.kdl`](examples/config.kdl) and [`examples/shared-look.kdl`](examples/shared-look.kdl)
- [Design and specification](docs/specs/2026-12-09-swaywardgreet.md)

## Developed with AI assistance

swaywardgreet was built largely with AI assistance. A human reviews every change and is responsible for it, following the Linux kernel's rule that [AI does not sign off](https://www.kernel.org/doc/html/next/process/coding-assistants.html).

License: GPL-3.0-or-later. See [LICENSE](LICENSE).
