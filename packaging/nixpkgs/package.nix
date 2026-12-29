{
  lib,
  cairo,
  fetchFromGitHub,
  installShellFiles,
  libGL,
  libxkbcommon,
  nix-update-script,
  pango,
  pkg-config,
  rustPlatform,
  scdoc,
  versionCheckHook,
  wayland,
}:

rustPlatform.buildRustPackage (finalAttrs: {
  pname = "swaywardgreet";
  version = "26.10.0-beta.2";

  src = fetchFromGitHub {
    owner = "swayward-wm";
    repo = "swaywardgreet";
    tag = "swaywardgreet-v${finalAttrs.version}";
    hash = "sha256-Zr3x3f1p5F38D3UzRcD7M72Qg6vgQncxjX3QYD6+ZBw=";
  };

  cargoHash = "sha256-k/G6dQh/NqqFzZ17+XIrO/HemGqrjwpHtnoSBw9NrI8=";

  __structuredAttrs = true;
  strictDeps = true;

  nativeBuildInputs = [
    installShellFiles
    pkg-config
    scdoc
  ];

  buildInputs = [
    cairo
    libGL
    libxkbcommon
    pango
    wayland
  ];

  # Full test suite runs in upstream CI.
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
    for example in examples/config.kdl examples/shared-look.kdl; do
      $out/bin/swaywardgreet validate -c "$example"
    done
  '';

  env.RUSTFLAGS = toString (
    map (arg: "-C link-arg=" + arg) [
      "-Wl,--push-state,--no-as-needed"
      "-lEGL"
      "-lwayland-client"
      "-lwayland-egl"
      "-Wl,--pop-state"
    ]
  );

  nativeInstallCheckInputs = [ versionCheckHook ];
  versionCheckProgramArg = "-V";
  doInstallCheck = true;

  passthru.updateScript = nix-update-script {
    extraArgs = [
      "--version-regex"
      "swaywardgreet-v(.*)"
    ];
  };

  meta = {
    description = "Wayland greetd greeter for the swayward-wm family";
    homepage = "https://github.com/swayward-wm/swaywardgreet";
    license = lib.licenses.gpl3Plus;
    maintainers = with lib.maintainers; [ martintrojer ];
    mainProgram = "swaywardgreet";
    platforms = lib.platforms.linux;
  };
})
