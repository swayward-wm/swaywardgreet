# swaywardgreet

Status: draft (post-refutation). Date: 2026-12-09.

## Problem

`swaywardlock` gives the swayward desktop a GPU-rendered KDL-configured lock
screen with blurred/vibrant backgrounds, Pango text, rounded shapes, animated
input fields, and the glowing ring. At boot, however, the login screen is a
separate program — usually `tuigreet` (a terminal UI), `regreet` (GTK), or
another shell's greeter — with a different config language, different shaders,
and a different visual identity.

`swaywardgreet` is the swayward family's `greetd` greeter. It shares the
rendering, animation, shader, and KDL widget crate (`swayward-ui`) with
`swaywardlock` so the login screen and the lock screen look and feel identical,
while keeping the greeter UI minimal, keyboard-first, and functional.

## Goals

1. **Unified look and feel with `swaywardlock`**: same Smithay GLES renderer,
   blur/vibrancy postprocess, shaders, animations, ring, input field, and KDL
   theme vocabulary via `swayward-ui`.
2. **Separate repo, shared `swayward-ui` crate**: `swaywardgreet` lives in its
   own repo (`swayward-wm/swaywardgreet`) with its own release and packaging.
   `swayward` itself is untouched (the `COPIED.md` boundary from `swayward`
   stays as-is so niri rebases are unaffected).
3. **Own KDL config with `include`**: `/etc/swaywardgreet/config.kdl` has
   greeter-specific root sections (`user`, `session`, `power`, `bindings`,
   greeter controls) and shares visual primitives and `include` so a common
   `/etc/swayward/shared-look.kdl` can be included by both `swaywardlock` and
   `swaywardgreet`.
4. **Minimal, functional, keyboard-first UX**: pre-selects the default or
   last-used user and session so you can type your password immediately on boot;
   cycle-in-place controls (keyboard + single-click) to switch user, switch
   session, or run power actions (suspend, reboot, reboot to UEFI
   firmware/BIOS, poweroff).
5. **Works with `greetd` on any `wlr-layer-shell-v1` (or `xdg-shell`)
   compositor**: runs inside an ephemeral locked-down `swayward` session (or
   `sway`, `niri`, `cage`) without bundling a custom compositor.

## Non-goals

- Bundling a Wayland compositor (unlike `noctalia-greeter`).
- Sharing crates with `swayward`. The `COPIED.md` + `contrib/copied-diff`
  boundary between `swayward` and `swayward-ui` stays intact.
- Calling `libpam` or `fprintd` directly. `greetd` owns the PAM conversation;
  `swaywardgreet` only speaks `greetd`'s IPC on `GREETD_SOCK`.
- X11 sessions (`xsessions`) in v1 (`greetd` does not start an X server;
  Wayland sessions only in v1, with custom `exec` sessions supported if an
  admin explicitly wants to wrap `startx`).
- `cmd[...]` shell-command labels (runs as unprivileged `greeter` before auth;
  omitted from `swaywardgreet`).
- Dropdown popovers, scrollbars, modal dialogs, or a general-purpose GUI
  toolkit. v1 uses cycle-in-place controls.
- Screencopy / screenshot-behind-blur (no locked desktop behind a greeter).
- A theme-sync daemon or custom polkit helper.

## Decisions and why

| # | Decision | Why |
|---|---|---|
| D1 | Separate repo `swayward-wm/swaywardgreet`, own release & packaging | Keeps greeter packaging (no `libpam`, ships greetd config example & tmpfiles/state dir) independent of `swaywardlock`'s PAM/security release gates |
| D2 | Extract `swayward-ui` crate shared by `swaywardlock` and `swaywardgreet`; leave `swayward` alone | `swaywardlock` already trimmed and decoupled niri's `render_helpers` / `swayward-config`. Sharing `swayward-ui` gives 1:1 visual parity with zero drift and zero impact on `swayward`'s niri rebases |
| D3 | `greetd_ipc` over `GREETD_SOCK` on a dedicated worker thread | `greetd` is Rust and `greetd_ipc` defines the canonical wire types. A worker thread keeps blocking socket I/O off the calloop Wayland/render loop |
| D4 | `wlr-layer-shell-v1` primary surface role (one fullscreen surface per output), `xdg-shell` for `--preview` and `cage` | `layer-shell` gives clean multi-monitor coverage on `swayward`/`sway`/`niri` without compositor-specific IPC |
| D5 | Own KDL root config (`/etc/swaywardgreet/config.kdl`), shared widget/theme nodes + `include` | Greeter has concepts a locker does not (users, sessions, power, focus/bindings), while shared visual nodes allow `include`ing a common theme file |
| D6 | Pre-selected default/last user + session; cycle-in-place controls (keyboard + single-click) | Matches `swaywardlock`'s instant password-entry flow and avoids building a custom GLES dropdown/scrollbar toolkit in v1 |
| D7 | Power actions via `systemctl --no-ask-password` / `loginctl` (with configurable command overrides), `reboot-to-firmware` gated on EFI + logind capability | Prevents polkit-agent hangs under the `greeter` user, hides firmware reboot when unsupported, and surfaces permission errors cleanly |
| D8 | `panic = "abort"` + rate-limited compositor wrapper | Clean exit lets the greeter compositor exit; wrapper avoids tight modeset-thrash loops on persistent boot errors |

## Shared crate boundary (`swayward-ui`)

To avoid duplicating `swaywardlock/src/surface.rs` (1,714 LOC of GLES texture
caching, damage tracking, blur/postprocess orchestration, and animation ticks),
`swayward-ui` owns both the low-level renderers **and** a role-agnostic
`WidgetCanvas` extracted from `surface.rs`.

### What moves into `swayward-ui`

- `animation/`: `Animation`, `Clock`, bezier, spring.
- `config/copied/`: `Color`, `CornerRadius`, `Gradient`, `Blur`, `Shadow`,
  `Animation*`, `MergeWith`, `ConfigParseResult`, `ConfigIncludeError`, macros.
- `config/widgets.rs`: `Background`, `RingIndicator`, `Shape`, `Label`,
  `ImageWidget`, `InputField`, `Common`, `Length`, `HAlign`, `VAlign`, etc.
  All relative asset paths (`background.path`, `image.path`) are resolved
  against the declaring file's `BasePath` at parse time before merging.
- `config/include`: reusable KDL `include` machinery parameterized over the
  caller's root node decoder (same recursion limit 10, max 100 files, max
  nesting 32).
- `render/`: all Smithay `GlesRenderer` elements, shaders, blur, postprocess,
  border, shadow, offscreen, background fitting + JPEG XL, shape, text,
  text_shadow, rotated, input_field, field_anim, ring, ring_anim.
- `canvas` (extracted from `surface.rs`): role-agnostic `WidgetCanvas` owning
  the EGL surface, `OutputDamageTracker`, `Cached` widget textures, layout,
  and animation ticks. Accepts a `&AuthView` and a caller-supplied variable
  resolver for `label` text substitution, and lets the caller append extra
  `CanvasElement`s (e.g. greeter controls) and query logical bounding rects.
- `textvars`: core `$VAR` substitution helper, extensible with caller-provided
  variables (`$USER`, `$SESSION`, `$PROMPT`, etc.).
- `egl.rs`, `secret.rs` (`SecretBuf` with `mlock` + `zeroize`; degrades with a
  warning if `mlock` hits `RLIMIT_MEMLOCK` under the `greeter` user).
- `AuthState`, `InputState`, and `AuthView` (decoupling `input_field.rs`,
  `ring.rs`, and `ring_anim.rs` from `LockState`), including:
  - `focused: bool` (so `input-field` can dim/unfocus when focus moves to user,
    session, or power controls),
  - `visible_text: Option<&str>` (for non-secret `Visible` PAM prompts and
    manual username editing).

### What stays private to each binary

- **`swaywardlock`**: `ext-session-lock-v1`, `screencopy.rs`, `auth.rs` (PAM),
  `fprint.rs`, `process.rs` (`-f`, `--ready-fd`, signals), `reload.rs`,
  `commands.rs` (`cmd[]` labels), `LockState`, lock-specific KDL root (`auth`,
  `general`).
- **`swaywardgreet`**: `wlr-layer-shell-v1`, `wp-cursor-shape-v1`, `greetd`
  IPC worker, user & session discovery, `state.kdl` persistence, focus &
  logical-space pointer hit-testing, power actions, greeter-specific KDL root
  (`user`, `session`, `power`, `bindings`, greeter controls).

### Hosting `swayward-ui`

`swayward-ui` lives as a **workspace member inside `swaywardlock`**
(`swaywardlock/crates/swayward-ui`), depended on by `swaywardgreet` via pinned
git rev (with local `[patch]` override during dev). Keeps `COPIED.md`,
`contrib/copied-diff`, the `smithay` git-rev pin, and `swaywardlock`'s full
render/shader CI gate in one place. Can be split into a standalone 3rd repo
later if a third consumer ever appears.

## Command line

```
swaywardgreet [OPTIONS]
swaywardgreet validate [-c PATH]
swaywardgreet sessions              # list discovered Wayland sessions and exit
swaywardgreet users                 # list discovered users and exit
swaywardgreet completions <SHELL>
```

| Flag | Meaning |
|---|---|
| `-c, --config PATH` | Config path. Also `SWAYWARDGREET_CONFIG`. Default: `/etc/swaywardgreet/config.kdl` |
| `--state-dir PATH` | Writable dir for `state.kdl`. Default: `/var/cache/swaywardgreet` (disabled if unwritable) |
| `--display NAME` | Wayland display to connect to |
| `--shell layer\|xdg` | Force surface role; default auto-selects `wlr-layer-shell-v1` if advertised, else `xdg-shell` |
| `--preview` | Draw in an `xdg-shell` window with a mock `greetd` backend and dry-run power actions (never executes real power commands); reload config on change |
| `--preview-output NAME` | Output name to emulate under `--preview` |
| `--no-fade-in` | Skip fade-in animation |
| `-v, --verbose` / `-q, --quiet` | Log level (`RUST_LOG` also works) |
| `-V, --version`, `-h, --help` | |

`swaywardgreet validate` parses the config (including all `include`s) and
warns if any included file or wallpaper path is not readable by the `greeter`
user (catching `0700` home-directory includes before reboot).

## Wayland surfaces & compositor launch

- **Primary mode (`wlr-layer-shell-v1`)**:
  - One `Overlay` layer surface per `wl_output`, anchored to all 4 edges with
    `exclusive_zone = -1`.
  - Only the **active output** holds `KeyboardInteractivity::Exclusive`; all
    other outputs hold `KeyboardInteractivity::None`.
  - Switching active output (on **pointer click** or configured hotkey — **not**
    `wl_pointer::enter`, so bumping the mouse mid-password does not teleport
    focus) sets the old output to `None`, the new output to `Exclusive`, and
    commits both.
  - On `layer_surface::closed` / output unplug, if the active output disappears,
    migrate the interactive UI and `Exclusive` keyboard focus to the first
    remaining output.
  - Bind `wp-cursor-shape-v1` (with `wl_cursor_theme` fallback if absent) so
    the pointer cursor is visible and shows a pointer/text cursor over
    interactive controls.
  - All hit-test bounding rectangles are recorded in **logical** surface
    coordinates (matching `wl_pointer` events) so fractional scaling works
    accurately.
- **Fallback / preview mode (`xdg-shell`)**: single toplevel window (fullscreen
  when not `--preview`, normal window under `--preview`).
- **Compositor integration (locked-down `swayward.kdl`)**:
  - `KeyboardInteractivity::Exclusive` does **not** block compositor
    keybindings. The shipped example `/etc/swaywardgreet/swayward.kdl` must
    explicitly disable all default desktop keybindings (terminal, launcher,
    screenshot, workspace/window binds), keeping only VT switching (if desired)
    and keyboard-layout switching.
  - Launch via a small wrapper script invoked from `spawn-at-startup` using
    `swayward`'s argv syntax (`spawn-at-startup "/usr/libexec/swaywardgreet-session"`):
    - Runs `swaywardgreet`.
    - On exit 0 (session started): exits the compositor immediately (`swaymsg
      exit` / `swayward msg action quit --skip-confirmation`).
    - On non-zero exit (crash): logs the failure, sleeps briefly (bounded
      backoff, e.g. 2 s) before exiting the compositor so `greetd` does not
      modeset-thrash in a tight loop and VT switching remains usable.

## `greetd` IPC & auth state machine

`swaywardgreet` connects to `$GREETD_SOCK` on a dedicated worker thread using
`greetd_ipc` framing (4-byte native-endian length + JSON).

### State machine

1. **Idle / Ready (pre-selected user)**:
   - User is pre-selected (config `user { default "..." }` → `state.kdl`
     `last-user` → first discovered user → manual entry mode if none).
   - **Lazy `CreateSession` (default)**: no `greetd` session is opened until
     the user submits. Opt-in `general { eager-session true }` opens
     `CreateSession` immediately on startup / user selection for
     fingerprint-first or smartcard-first PAM stacks.
2. **Submit & multi-step PAM loop**:
   - In lazy mode, the user's pre-typed `SecretBuf` is held as
     `pending_secret` and `CreateSession { username }` is sent.
   - Loop on `Response`:
     - `AuthMessage { Secret, msg }`:
       - If `pending_secret` is `Some(buf)` (first prompt in lazy mode): take
         and send `PostAuthMessageResponse { response: Some(buf) }`, zeroizing
         `buf` immediately after write.
       - Otherwise (follow-up secret prompt or eager mode): show `msg` in
         `$PROMPT`, focus input in masked mode, and wait for user submit.
     - `AuthMessage { Visible, msg }`:
       - Zeroize and drop any unused `pending_secret` (never leak a pre-typed
         password into a visible prompt!).
       - Show `msg` in `$PROMPT`, focus input in **visible** (unmasked) text
         mode, and wait for user submit.
     - `AuthMessage { Info, msg }` / `AuthMessage { Error, msg }`:
       - Zeroize and drop any unused `pending_secret` on `Error`.
       - Display `msg` in the status/prompt banner and **immediately** send
         `PostAuthMessageResponse { response: None }` (required by `greetd` to
         advance the PAM conversation).
     - `Success`:
       - Zeroize any unused `pending_secret`.
       - Persist `last-user` and `last-session` to `state.kdl` (best-effort).
       - Send `StartSession { cmd, env }`.
       - Wait for `StartSession` reply:
         - `Success` → exit 0 immediately (do not delay handoff with a long
           fade-out; let `greetd` start the user session right away).
         - `Error` → display error banner, reset to Ready.
     - `Error { AuthError, description }`:
       - Zeroize `pending_secret`, trigger failure styling (ring shake /
         input-field fail color + `$FAIL`), reset worker to Idle (in `greetd`,
         `AuthError` tears down the session worker, so the next submit starts a
         fresh `CreateSession`).
     - `Error { Error, description }`:
       - Show error banner, reset connection/session state.
3. **Cancel / Switch user**:
   - **Between requests** (waiting for user input after an `AuthMessage`): send
     `CancelSession`, wait for reply, clear buffers, return to Idle.
   - **In-flight** (worker thread blocked in `read()` during slow PAM /
     `pam_fprintd` / `faildelay`): `greetd` is synchronous on a single Unix
     stream, so `CancelSession` cannot be sent on that socket. The main thread
     shuts down the socket fd (`shutdown(SHUT_RDWR)`), unblocking the worker
     thread immediately; `greetd` tears down the abandoned session worker, and
     the worker reconnects a fresh `UnixStream` to `$GREETD_SOCK` with bounded
     backoff on error.

### Session discovery (Wayland-only in v1)

- Scans `/usr/share/wayland-sessions/*.desktop` (configurable via
  `session { wayland-dirs ... }`) plus any explicit `custom-session` entries in
  KDL.
- Parses `Name`, `Exec`, `TryExec`, `Hidden`, `NoDisplay`, `DesktopNames` per
  the freedesktop Desktop Entry spec:
  - Filters out `Hidden=true`, `NoDisplay=true`, and failed `TryExec`.
  - Unescapes and tokenizes `Exec` per Desktop Entry quoting rules and strips
    field codes (`%f`, `%F`, `%u`, `%U`, `%i`, `%c`, `%k`, converting `%%` →
    `%`) into `cmd: Vec<String>`.
  - Sets `env`: `XDG_SESSION_TYPE=wayland`, `XDG_SESSION_DESKTOP=<first
    DesktopName>`, and `XDG_CURRENT_DESKTOP=<DesktopNames joined with ':'>`
    (converting Desktop Entry's `;`-separated list to `:`-separated).

### User discovery

- Enumerates accounts via NSS (`getpwent`), so local `/etc/passwd`, SSSD/LDAP,
  and `systemd-homed` accounts are all discovered.
- Reads `UID_MIN` / `UID_MAX` from `/etc/login.defs` when present, falling back
  to `1000..=60000` (e.g. NixOS).
- Excludes non-login shells by checking the shell's basename against
  `nologin` / `false` (handles `/sbin/nologin`, `/usr/bin/nologin`,
  `/run/current-system/sw/bin/nologin`, `/bin/false`).
- Supports `user { show-users false }` (hides the user list on shared machines)
  and manual username entry.

## UI, selection & power actions

Minimal, cycle-in-place design that preserves `swaywardlock`'s visual identity:

- **Default screen**: wallpaper/blur/vibrancy + clock + ring and/or
  `input-field`, plus compact pill controls:
  - **User pill**: shows `$USER` (or `$DISPLAY_NAME`). Click / scroll / `F2`
    cycles through discovered users; pressing `e` (or selecting `"Other..."`
    when `allow-manual true`) switches the input field into unmasked username
    entry mode (`Enter` confirms the username and returns to password entry).
  - **Session pill**: shows active session name (e.g. `swayward`). Click /
    scroll / `F3` cycles through discovered Wayland sessions.
  - **Power bar**: compact corner strip of buttons (`suspend`, `reboot`,
    `reboot-to-firmware`, `poweroff`). When `confirm true` is set on an action,
    the first click/Enter changes the button label inline to `"Reboot?"` for
    3 s; a second press fires the command (no modal dialog).
- **Keyboard navigation** (100% mouse-free):
  - `Tab` / `Shift+Tab`: cycle focus between password input, user pill,
    session pill, and power buttons.
  - `←` / `→` (or `↑` / `↓`): cycle active pill value or move between power
    buttons.
  - `Enter` / `Space`: submit input or activate focused control.
  - `Esc`: cancel in-flight auth, cancel manual username edit, clear inline
    power confirm, and return focus to password input.
  - Configurable quick keys in `bindings { ... }` (defaults: `F2` cycle user,
    `F3` cycle session, `F10` focus power bar).
- **Pointer interaction**:
  - Single-click focuses/cycles pills or activates power buttons; scroll wheel
    over user/session pill cycles values.
- **Power actions**:
  - Always invoke `systemctl --no-ask-password <verb>` (fallback `loginctl
    --no-ask-password <verb>`) in a dedicated process group with a 5 s timeout,
    surfacing stderr in the UI error banner if denied rather than hanging on a
    missing polkit agent.
  - `reboot-to-firmware`: **hidden** unless `/sys/firmware/efi` exists **and**
    logind reports firmware reboot is supported/allowed (checked at startup via
    `loginctl`/D-Bus `CanRebootToFirmwareSetup` returning `"yes"`, or forced
    visible if an explicit `command` override is configured). Docs include the
    10-line polkit rule snippet for distros whose default policy restricts
    `org.freedesktop.login1.set-reboot-to-firmware-setup` for `greeter`.
  - Under `--preview`, power actions only log / display a dry-run banner and
    never execute commands.

## KDL configuration & `include`

Config path: `/etc/swaywardgreet/config.kdl` (overridable by `-c` or
`SWAYWARDGREET_CONFIG`). Uses `swayward-ui`'s `include` resolver.

- **Merge semantics across `include`**:
  - Repeatable widgets (`label`, `shape`, `image`) append in file order.
  - Singleton sections (`general`, `user`, `session`, `power`, `animations`,
    `user-selector`, `session-selector`) merge field-by-field (`MergeWith`),
    later values winning.
  - `background { path "screenshot" }` in an included `swaywardlock` file logs a
    warning and falls back to `background.color` rather than failing config
    load.
  - `cmd[...]` in an included `label` logs a warning and renders empty rather
    than executing a command or failing config load.

Example `/etc/swaywardgreet/config.kdl`:

```kdl
// Shared wallpaper, blur, colors, clock, ring/input-field styling
// (keep in /etc/swayward/ so the unprivileged `greeter` user can read it):
include "/etc/swayward/shared-look.kdl"

general {
    hide-cursor false
    eager-session false
    fail-timeout-ms 3000
}

user {
    default "martintrojer"
    remember-last true
    show-users true
    allow-manual true
}

session {
    default "swayward"
    remember-last true
    wayland-dirs "/usr/share/wayland-sessions"
}

power {
    position "bottom-right"
    actions "suspend" "reboot" "reboot-to-firmware" "poweroff"
    confirm false
    // Optional per-action override:
    // reboot-to-firmware { command "systemctl --no-ask-password reboot --firmware-setup" }
}

user-selector {
    position 0 -180
    halign "center"
    valign "center"
    font "Sans 13"
}

session-selector {
    position 0 -220
    halign "center"
    valign "center"
    font "Sans 13"
}
```

### Template variables (`$VAR`) in `label`

- `$USER`, `$DISPLAY_NAME` (GECOS full name if set, else `$USER`)
- `$SESSION` (selected session `Name`)
- `$PROMPT` (current greetd auth message)
- `$FAIL`, `$ATTEMPTS`, `$LAYOUT`, `$TIME`

## State persistence

Stored at `--state-dir/state.kdl` (default `/var/cache/swaywardgreet/state.kdl`,
directory owned `0700 greeter:greeter`):
- Stores **only** `last-user` (username) and `last-session` (`.desktop`
  filename / custom session id) — **never** a raw `Exec` command string.
- Atomic write via random `O_EXCL` temp file + `rename` in the same directory.
- On load, if the saved user or session no longer exists, falls back cleanly to
  config defaults / first discovered entry.
- If `--state-dir` is missing or read-only, degrades silently without blocking
  login.

## Security & failure modes

- Unprivileged `greeter` user; no setuid, no direct PAM, no `cmd[...]` shell
  execution.
- Locked-down example `swayward.kdl` with all default desktop keybindings
  cleared.
- `SecretBuf` (`mlock` + `zeroize`, graceful warning on `RLIMIT_MEMLOCK`)
  zeroed immediately after socket write, on cancel, on user switch, on
  non-secret prompt, and on drop.
- **Broken config fallback**: if `/etc/swaywardgreet/config.kdl` fails to parse
  at boot, fall back to built-in default widgets + greeter controls and show a
  config-error banner so the user can still log in and fix it.
- **`GREETD_SOCK` disconnect**: display error banner, reconnect with bounded
  backoff on next submit (or exit cleanly if socket is permanently gone).
- **Power command timeouts**: own process group, `--no-ask-password`, 5 s
  timeout, stderr surfaced in UI on failure.

## Testing & gates

1. **Unit tests**:
   - `greetd` IPC state machine against an in-process mock `UnixStream`
     `greetd` server: lazy password, eager session, `Visible` follow-up (OTP),
     `Info`/`Error` auto-ack, `AuthError` + fresh `CreateSession`, in-flight
     cancel via socket shutdown + reconnect, `StartSession` error.
   - `.desktop` Wayland session parser (quoting, field codes, `TryExec`,
     `Hidden`, `NoDisplay`, `;` → `:` `DesktopNames`).
   - NSS user discovery + `/etc/login.defs` fallback + shell filtering.
   - KDL config parsing, `include`, relative path resolution, `screenshot` /
     `cmd[...]` warning fallbacks, broken-config fallback.
   - Focus traversal, cycle-in-place state, logical-coordinate hit-testing.
   - Power action EFI + logind capability gating, `--no-ask-password`, timeout.
2. **Headless Wayland e2e tests**:
   - Run `swaywardgreet` against headless `swayward` (or `sway`) + mock
     `GREETD_SOCK`; drive keyboard + pointer input and verify `CreateSession` →
     `PostAuthMessageResponse` → `StartSession` and exit 0.
3. **Interactive preview**:
   - `swaywardgreet --preview` with mock `greetd` and dry-run power actions.
