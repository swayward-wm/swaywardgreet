# Adapted from swaywardlock/flake.nix.
{
  description = "swaywardgreet: A Wayland greetd greeter for the swayward-wm family.";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

  outputs =
    { self, nixpkgs }:
    let
      swaywardgreet-package =
        {
          lib,
          rustPlatform,
          pkg-config,
          installShellFiles,
          scdoc,
          cairo,
          pango,
          libGL,
          libxkbcommon,
          wayland,
        }:
        rustPlatform.buildRustPackage {
          pname = "swaywardgreet";
          version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package.version;

          src = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.unions [
              ./contrib
              ./docs
              ./examples
              ./LICENSE
              ./README.md
              ./src
              ./Cargo.toml
              ./Cargo.lock
            ];
          };

          cargoLock.lockFile = ./Cargo.lock;
          strictDeps = true;
          nativeBuildInputs = [
            pkg-config
            installShellFiles
            scdoc
          ];

          buildInputs = [
            cairo
            pango
            libGL
            libxkbcommon
            wayland
          ];

          # Full test suite runs in CI via nix develop.
          doCheck = false;

          postInstall = ''
            installShellCompletion --cmd swaywardgreet \
              --bash <($out/bin/swaywardgreet completions bash) \
              --fish <($out/bin/swaywardgreet completions fish) \
              --zsh <($out/bin/swaywardgreet completions zsh)
            scdoc < docs/swaywardgreet.1.scd > swaywardgreet.1
            installManPage swaywardgreet.1
            install -Dm755 contrib/swaywardgreet-session $out/libexec/swaywardgreet-session
            substituteInPlace $out/libexec/swaywardgreet-session \
              --replace-fail 'swaywardgreet "$@"' "$out/bin/swaywardgreet \"\$@\""
            mkdir -p $out/share/doc/swaywardgreet
            cp -r docs examples $out/share/doc/swaywardgreet/
            install -m644 README.md LICENSE $out/share/doc/swaywardgreet/
            # swayward.kdl is a compositor config, not a greeter config: do not validate it here.
            for example in examples/config.kdl examples/shared-look.kdl; do
              $out/bin/swaywardgreet validate -c "$example"
            done
          '';

          env.RUSTFLAGS = toString (
            map (arg: "-C link-arg=" + arg) [
              # Required for dlopen() discovery through ELF NEEDED/RPATH.
              "-Wl,--push-state,--no-as-needed"
              "-lEGL"
              "-lwayland-client"
              "-lwayland-egl"
              "-Wl,--pop-state"
            ]
          );

          meta = {
            description = "Wayland greetd greeter for the swayward-wm family";
            homepage = "https://github.com/swayward-wm/swaywardgreet";
            license = lib.licenses.gpl3Plus;
            mainProgram = "swaywardgreet";
            platforms = lib.platforms.linux;
          };
        };

      inherit (nixpkgs) lib;
      systems = lib.intersectLists lib.systems.flakeExposed lib.platforms.linux;
      forAllSystems = lib.genAttrs systems;
      nixpkgsFor = forAllSystems (system: nixpkgs.legacyPackages.${system});
    in
    {
      checks = forAllSystems (system: {
        inherit (self.packages.${system}) swaywardgreet-debug;
      });

      devShells = forAllSystems (
        system:
        let
          pkgs = nixpkgsFor.${system};
          rustfmt' = pkgs.rustfmt.override { asNightly = true; };
          inherit (self.packages.${system}) swaywardgreet;
        in
        {
          default = pkgs.mkShell {
            packages = [
              pkgs.rustc
              pkgs.cargo
              pkgs.clippy
              rustfmt'
              pkgs.git
              (pkgs.python3.withPackages (ps: [
                ps.pytest
                ps.pytest-timeout
              ]))
              pkgs.zsh
              pkgs.scdoc
              pkgs.shellcheck
              pkgs.sway
              pkgs.grim
              pkgs.wtype
              pkgs.mesa
            ];
            nativeBuildInputs = [ pkgs.pkg-config ];
            buildInputs = swaywardgreet.buildInputs;
            # Append to RUSTFLAGS; replacing it breaks dlopen() library discovery.
            env = {
              RUSTFLAGS = swaywardgreet.RUSTFLAGS;
              # Match libglvnd's glibc inside nix develop so headless EGL/GLES2 works out of the box.
              __EGL_VENDOR_LIBRARY_DIRS = "${pkgs.mesa}/share/glvnd/egl_vendor.d";
              LIBGL_DRIVERS_PATH = "${pkgs.mesa}/lib/dri";
            };
          };
        }
      );

      formatter = forAllSystems (system: nixpkgsFor.${system}.nixfmt-rfc-style);

      packages = forAllSystems (
        system:
        let
          swaywardgreet = nixpkgsFor.${system}.callPackage swaywardgreet-package { };
        in
        {
          inherit swaywardgreet;
          swaywardgreet-debug = swaywardgreet.overrideAttrs (
            newAttrs: oldAttrs: {
              pname = oldAttrs.pname + "-debug";
              cargoBuildType = "debug";
              cargoCheckType = newAttrs.cargoBuildType;
              dontStrip = true;
            }
          );
          default = swaywardgreet;
        }
      );

      overlays.default = final: _: {
        swaywardgreet = final.callPackage swaywardgreet-package { };
      };

      nixosModules = rec {
        swaywardgreet =
          {
            config,
            lib,
            pkgs,
            ...
          }:
          let
            cfg = config.programs.swaywardgreet;
            system = pkgs.stdenv.hostPlatform.system;
          in
          {
            options.programs.swaywardgreet = {
              enable = lib.mkEnableOption "swaywardgreet, Wayland greeter for greetd in the swayward-wm family";

              package = lib.mkOption {
                type = lib.types.package;
                default = self.packages.${system}.swaywardgreet;
                defaultText = lib.literalExpression "swaywardgreet.packages.\${pkgs.stdenv.hostPlatform.system}.swaywardgreet";
                description = "The swaywardgreet package to install.";
              };
            };

            config = lib.mkIf cfg.enable {
              environment.systemPackages = [ cfg.package ];
            };
          };

        default = swaywardgreet;
      };
    };
}
