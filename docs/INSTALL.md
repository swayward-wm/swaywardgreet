# Installing swaywardgreet

`swaywardgreet` is a Linux Wayland greeter for `greetd`. Prebuilt packages are
published for Debian/Ubuntu (APT), Arch Linux (Pacman), Fedora (Copr), Nix,
and GitHub Releases.

## Debian / Ubuntu (APT)

Signed APT repository (Ubuntu 24.04, `amd64`; Debian is untested):

```sh
curl -fsSL https://martintrojer.github.io/apt/martintrojer.gpg \
  | sudo tee /usr/share/keyrings/martintrojer.gpg >/dev/null

cat <<'EOF' | sudo tee /etc/apt/sources.list.d/martintrojer.sources >/dev/null
Types: deb
URIs: https://martintrojer.github.io/apt
Suites: stable
Components: main
Signed-By: /usr/share/keyrings/martintrojer.gpg
EOF

sudo apt update
sudo apt install swaywardgreet
```

## Arch Linux (Pacman)

Signed Pacman repository (works natively with `pacman`, `paru`, and `yay`):

```sh
curl -fsSL https://martintrojer.github.io/arch/martintrojer.asc | sudo pacman-key --add -
sudo pacman-key --lsign-key 93E2ECB818B105C553936FE2D588210C663CD427

cat <<'EOF' | sudo tee -a /etc/pacman.conf >/dev/null

[martintrojer]
Server = https://martintrojer.github.io/arch/$arch
EOF

sudo pacman -Syu swaywardgreet
```

## Fedora (Copr)

```sh
sudo dnf copr enable martintrojer/swaywardgreet
sudo dnf install swaywardgreet
```

## Nix / NixOS

Install from the flake:

```sh
nix profile install github:swayward-wm/swaywardgreet
```

Or add `github:swayward-wm/swaywardgreet` as a flake input, import its
`nixosModules.default`, and set `programs.swaywardgreet.enable = true`. That
only installs the package: configure `services.greetd` separately to run it
(see [USING.md](USING.md)).

## GitHub Releases

Prebuilt `.deb`, `.rpm`, `.pkg.tar.zst`, and Ubuntu tarballs (with `.sha256`
checksums) are attached to every release on the
[Releases page](https://github.com/swayward-wm/swaywardgreet/releases).

## From source

```sh
git clone https://github.com/swayward-wm/swaywardgreet.git
cd swaywardgreet
cargo build --release --locked
```

See [USING.md](USING.md) for `greetd` setup and configuration.
