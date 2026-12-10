swaywardgreet(1)

# NAME

swaywardgreet - greetd greeter for the swayward-wm family

# SYNOPSIS

*swaywardgreet* [_OPTIONS_]++
*swaywardgreet validate* [*-c* _PATH_]++
*swaywardgreet sessions* [*-c* _PATH_]++
*swaywardgreet users*++
*swaywardgreet completions* <_SHELL_>

# DESCRIPTION

swaywardgreet is a login screen for greetd. It speaks greetd's IPC on the socket named by
*GREETD_SOCK*; greetd owns PAM. It runs as an unprivileged user inside a Wayland compositor
that offers wlr-layer-shell-v1 (or xdg-shell), such as a locked-down swayward session, sway,
niri or cage, and draws with the same renderer and KDL vocabulary as swaywardlock.

The last user and session are pre-selected, so you can type the password immediately. When
login succeeds the greeter exits with status 0 and greetd starts the session. Only Wayland
sessions are offered.

Without a subcommand swaywardgreet runs the greeter.

# COMMANDS

*validate*
	Parse the config and everything it includes and report problems. Warns about files the
	_greeter_ user cannot read. Exits non-zero on error.

*sessions*
	List the Wayland sessions the greeter would offer and exit: _.desktop_ files from
	_session { wayland-dirs }_ plus _custom-session_ entries. When _wayland-dirs_ is omitted
	(or the config is missing/broken), searches _<dir>/wayland-sessions_ for each entry in
	*XDG_DATA_DIRS*, followed by _/usr/local/share/wayland-sessions_ and
	_/usr/share/wayland-sessions_.

*users*
	List the discovered login accounts and exit. Ignores the config, including _show-users_.

*completions* _SHELL_
	Print shell completions for bash, elvish, fish, powershell or zsh.

# OPTIONS

*-c*, *--config* _CONFIG_
	Config file. Default _/etc/swaywardgreet/config.kdl_. The flag wins over
	*SWAYWARDGREET_CONFIG*. Global: it also applies to the subcommands.

*--state-dir* _DIR_
	Writable directory for _state.kdl_, which stores the last user and session. Default
	_/var/cache/swaywardgreet_. If it is missing or read-only, login still works.

*--display* _NAME_
	Wayland display to connect to.

*--shell* _layer_|_xdg_
	Force the surface role. By default layer-shell is used when the compositor offers it,
	otherwise xdg-shell.

*--preview*
	Draw in a window with a mock greetd backend and dry-run power actions, which are logged
	and never executed. Users and sessions are real (NSS accounts and session files); the
	mock greetd accepts any non-empty password except "wrong". The config reloads when it
	changes.

*--preview-output* _NAME_
	Output name to emulate under *--preview*.

*--no-fade-in*
	Skip the fade-in animation.

*-v*, *--verbose*
	More logging. Repeatable. Conflicts with *--quiet*.

*-q*, *--quiet*
	Less logging.

*-V*, *--version*
	Print the version and exit.

*-h*, *--help*
	Print help and exit.

# KEYS

*Enter*
	Submit the password, open or choose from the focused dropdown, confirm an inline
	username, or press the focused power button.

*Tab*, *Shift+Tab*
	Move focus between the password field, user, session and power buttons.

*Left*, *Right*, *Up*, *Down*
	Move inside an open dropdown (*Up*/*Down* + *Enter*), quick-cycle a closed pill
	(*Left*/*Right*), open a dropdown (*Down*), or move between power buttons.

*F2*, *F3*, *F10*
	Focus and cycle user, focus and cycle session, focus the power bar. Configurable in
	_bindings_.

*e*
	With the user pill focused and _allow-manual_ true, edit a username inline inside the
	user pill (*Enter* or *Tab* confirms and returns focus to the password field).
	Alternatively pick _Other..._ from the user dropdown, or cycle onto _Other..._ and
	press *Enter*.

*Escape*
	Close an open dropdown; otherwise cancel the login in progress, inline username editing
	or a pending power confirmation, and return focus to the password field.

# CONFIGURATION

The config is KDL. Root nodes: _general_, _user_, _session_, _custom-session_, _power_,
_bindings_, _user-selector_, _session-selector_, _animations_, and the widgets _background_,
_label_, _shape_, _image_, _ring-indicator_ and _input-field_. _include_ "_path_" reads another
file in place; widgets append and settings sections merge field by field, later values
winning. See the example config for every setting.

A missing config gives the built-in look. A config that fails to parse also gives the
built-in look, with the error shown in a banner.

_background_ with path "screenshot", _cmd[...]_ labels (such as custom _date_ commands) and
_reload-cmd_ are not supported: they are ignored with a warning.

Label variables (built-in, no shell required; *$USER*, *$DISPLAY_NAME* and *$SESSION* expand
from the currently selected user and session): *$USER*, *$DISPLAY_NAME*, *$SESSION*,
*$PROMPT*, *$FAIL*, *$ATTEMPTS*, *$LAYOUT*, *$TIME*, *$TIME12*.

_user-selector_ and _session-selector_ accept _position_, _halign_, _valign_, _min-width_,
_font_, _color_, _background_, _rounding_, _padding_, _border-color_, _border-size_,
_hover-border-color_, _focus-border-color_, _chevron_ (empty string hides it), _chevron-open_,
_chevron-font_, _chevron-color_, _menu-background_, _menu-border-color_, _menu-highlight_,
_menu-highlight-color_, _menu-rounding_, _menu-gap_ and _menu-align_ (_left_|_center_|_right_).

_power_ accepts _position_, _actions_, _confirm_, _show-labels_, _size_, _padding_, _gap_,
_margin_, _rounding_, _font_, _confirm-font_, _color_, _background_, _border-color_,
_border-size_, _hover-color_, _hover-background_, _focus-border-color_, _confirm-color_,
_confirm-background_ and _confirm-border-color_. Per-action blocks (_suspend_, _reboot_,
_reboot-to-firmware_, _poweroff_) accept _command_, _confirm_, _icon_, _label_,
_confirm-label_ and _accent_.

# POWER ACTIONS

_suspend_, _reboot_, _reboot-to-firmware_ and _poweroff_ try, in order:

. *systemctl --no-ask-password* _verb_
. logind over D-Bus: *busctl --system call org.freedesktop.login1 /org/freedesktop/login1 org.freedesktop.login1.Manager* _method_
. *loginctl --no-ask-password* _verb_ (elogind)

The next candidate is tried only when the previous program is not installed (ENOENT); a command that runs and fails is reported, not
retried. Each runs with a 5 second timeout. _reboot-to-firmware_ is hidden unless
the system booted with EFI and logind allows it, or a _command_ override is configured. The
_greeter_ user usually needs a polkit rule; see the example 50-swaywardgreet-power.rules.

# ENVIRONMENT

*GREETD_SOCK*
	greetd's IPC socket. Set by greetd.

*SWAYWARDGREET_CONFIG*
	Config file, overridden by *--config*.

*SWAYWARDGREET_ARGS*
	Extra arguments for swaywardgreet, read by the swaywardgreet-session wrapper only.

*XDG_DATA_DIRS*
	Colon-separated data directories searched for _wayland-sessions/\*.desktop_ when
	_session { wayland-dirs }_ is not set.

*RUST_LOG*
	Log filter.

# FILES

_/etc/swaywardgreet/config.kdl_
	Greeter config.

_/etc/swaywardgreet/swayward.kdl_
	Locked-down compositor config for the greeter session.

_/etc/swayward/shared-look.kdl_
	Look shared with swaywardlock, included from the config.

_/var/cache/swaywardgreet/state.kdl_
	Last user and session.

_/usr/libexec/swaywardgreet-session_
	Wrapper that runs the greeter and then ends the compositor, waiting 2 seconds first after
	a failure.

_/usr/share/wayland-sessions/\*.desktop_
	Discovered sessions.

# EXIT STATUS

0 on success; for the greeter, 0 means a session was started. Non-zero on error or when
_validate_ finds a problem.

# SEE ALSO

greetd(1), greetd(5), swaywardlock(1), swayward(1)
