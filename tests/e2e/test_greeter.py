"""Headless Wayland end-to-end tests for swaywardgreet."""

import getpass
import re
import signal
import time

from virtual_pointer import VirtualPointer


def _crop_rgb(w: int, h: int, rgb: bytes, x0: int, y0: int, x1: int, y1: int) -> bytes:
    """Extract a rectangular sub-region [x0, x1) x [y0, y1) from packed RGB24 bytes."""
    assert 0 <= x0 < x1 <= w and 0 <= y0 < y1 <= h
    out = bytearray()
    row_stride = w * 3
    for y in range(y0, y1):
        start = y * row_stride + x0 * 3
        out.extend(rgb[start : start + (x1 - x0) * 3])
    return bytes(out)


def _count_reddish_pixels(region_rgb: bytes) -> int:
    """Count pixels whose red channel clearly dominates green and blue (error banner palette)."""
    count = 0
    for i in range(0, len(region_rgb), 3):
        r, g, b = region_rgb[i], region_rgb[i + 1], region_rgb[i + 2]
        if r > g + 40 and r > b + 40 and r >= 100:
            count += 1
    return count


def _count_changed_pixels(before: bytes, after: bytes, threshold: int = 12) -> int:
    """Count RGB pixels whose max channel delta exceeds `threshold`."""
    assert len(before) == len(after)
    changed = 0
    for i in range(0, len(before), 3):
        if (
            abs(before[i] - after[i]) > threshold
            or abs(before[i + 1] - after[i + 1]) > threshold
            or abs(before[i + 2] - after[i + 2]) > threshold
        ):
            changed += 1
    return changed


def test_full_login_flow(greet_env):
    """Full layer-shell login: password -> greetd create/post/start -> exit 0 + state.kdl."""
    user = getpass.getuser()
    greet_env.write_session(
        "swayward.desktop",
        name="Swayward",
        exec_cmd="/usr/bin/swayward --session",
        desktop_names="swayward",
    )
    conf = greet_env.write_config(default_user=user, default_session="swayward.desktop")

    def handler(req, _state):
        kind = req["type"]
        if kind == "create_session":
            return {
                "type": "auth_message",
                "auth_message_type": "secret",
                "auth_message": "Password:",
            }
        if kind == "post_auth_message_response":
            if req.get("response") == "correct-horse":
                return {"type": "success"}
            return {
                "type": "error",
                "error_type": "auth_error",
                "description": "wrong password",
            }
        if kind == "start_session":
            return {"type": "success"}
        return {"type": "error", "error_type": "error", "description": f"unexpected {kind}"}

    srv = greet_env.mock_greetd(handler)
    proc = greet_env.start_greeter(
        config=conf,
        args=("--shell", "layer"),
        greetd_sock=srv.sock_path,
    )

    greet_env.wtype("correct-horse", "-k", "Return")

    rc = proc.wait(timeout=10)
    assert rc == 0, f"expected exit 0, got {rc}\n{greet_env.log_text('greet.log')}"

    types = [r["type"] for r in srv.requests]
    assert types == [
        "create_session",
        "post_auth_message_response",
        "start_session",
    ], f"unexpected request sequence: {srv.requests!r}"

    assert srv.requests[0]["username"] == user
    assert srv.requests[1]["response"] == "correct-horse"
    assert srv.requests[2]["cmd"] == ["/usr/bin/swayward", "--session"]
    assert "XDG_SESSION_TYPE=wayland" in srv.requests[2]["env"]

    state_file = greet_env.state_dir / "state.kdl"
    assert state_file.is_file(), "state.kdl was not written on login"
    state_text = state_file.read_text()
    lines = [ln.strip() for ln in state_text.splitlines() if ln.strip()]
    assert lines == [
        f'last-user "{user}"',
        'last-session "swayward.desktop"',
    ], f"unexpected state.kdl contents: {state_text!r}"
    assert "/usr/bin/swayward" not in state_text


def test_wrong_password_then_retry(greet_env):
    """AuthError sends cancel_session, keeps greeter alive, and retry opens a fresh session."""
    user = getpass.getuser()
    greet_env.write_session("swayward.desktop", name="Swayward", exec_cmd="/usr/bin/swayward")
    conf = greet_env.write_config(default_user=user, default_session="swayward.desktop")

    def handler(req, state):
        kind = req["type"]
        if kind == "create_session":
            if state.get("configuring"):
                return {
                    "type": "error",
                    "error_type": "error",
                    "description": "a session is already being configured",
                }
            state["configuring"] = True
            state["attempts"] = state.get("attempts", 0) + 1
            return {
                "type": "auth_message",
                "auth_message_type": "secret",
                "auth_message": "Password:",
            }
        if kind == "post_auth_message_response":
            if req.get("response") == "right-pw":
                return {"type": "success"}
            return {
                "type": "error",
                "error_type": "auth_error",
                "description": "Authentication failure",
            }
        if kind == "cancel_session":
            state["configuring"] = False
            return {"type": "success"}
        if kind == "start_session":
            state["configuring"] = False
            return {"type": "success"}
        return {"type": "error", "error_type": "error", "description": f"unexpected {kind}"}

    srv = greet_env.mock_greetd(handler)
    proc = greet_env.start_greeter(
        config=conf,
        args=("--shell", "layer"),
        greetd_sock=srv.sock_path,
    )

    # First attempt: wrong password.
    greet_env.wtype("wrong-pw", "-k", "Return")
    # Wait until the greeter itself has applied AuthFailed and redrawn (logged by
    # App::drain_greetd_events in src/app.rs; keep in sync).
    greet_env.wait_for_log("greetd event applied: auth_failed", proc=proc)
    assert proc.poll() is None, (
        f"greeter exited prematurely after auth_error (rc={proc.poll()}):\n"
        f"{greet_env.log_text('greet.log')}"
    )

    # Second attempt: right password must open a fresh create_session.
    greet_env.wtype("right-pw", "-k", "Return")
    rc = proc.wait(timeout=10)
    assert rc == 0, f"expected exit 0 after retry, got {rc}\n{greet_env.log_text('greet.log')}"

    types = [r["type"] for r in srv.requests]
    assert types == [
        "create_session",
        "post_auth_message_response",
        "cancel_session",
        "create_session",
        "post_auth_message_response",
        "start_session",
    ], f"unexpected request sequence: {srv.requests!r}"
    assert srv.requests[1]["response"] == "wrong-pw"
    assert srv.requests[4]["response"] == "right-pw"


def test_multistep_visible_otp_prompt(greet_env):
    """Multi-step PAM flow: secret password -> visible OTP prompt -> start_session -> exit 0."""
    user = getpass.getuser()
    greet_env.write_session("swayward.desktop", name="Swayward", exec_cmd="/usr/bin/swayward")
    conf = greet_env.write_config(default_user=user, default_session="swayward.desktop")

    def handler(req, state):
        kind = req["type"]
        if kind == "create_session":
            state["step"] = "password"
            return {
                "type": "auth_message",
                "auth_message_type": "secret",
                "auth_message": "Password:",
            }
        if kind == "post_auth_message_response":
            if state.get("step") == "password":
                assert req.get("response") == "my-secret"
                state["step"] = "otp"
                return {
                    "type": "auth_message",
                    "auth_message_type": "visible",
                    "auth_message": "OTP:",
                }
            if state.get("step") == "otp":
                if req.get("response") == "654321":
                    return {"type": "success"}
                return {
                    "type": "error",
                    "error_type": "auth_error",
                    "description": "invalid OTP",
                }
        if kind == "start_session":
            return {"type": "success"}
        return {"type": "error", "error_type": "error", "description": f"unexpected {kind}"}

    srv = greet_env.mock_greetd(handler)
    proc = greet_env.start_greeter(
        config=conf,
        args=("--shell", "layer"),
        greetd_sock=srv.sock_path,
    )

    greet_env.wtype("my-secret", "-k", "Return")
    # Wait until the greeter has applied the visible OTP prompt and exited Validating state
    # (logged by App::drain_greetd_events in src/app.rs; keep in sync).
    greet_env.wait_for_log("greetd event applied: prompt (visible)", proc=proc)
    assert proc.poll() is None, "greeter exited before OTP prompt was answered"

    greet_env.wtype("654321", "-k", "Return")
    rc = proc.wait(timeout=10)
    assert rc == 0, f"expected exit 0 after OTP, got {rc}\n{greet_env.log_text('greet.log')}"

    types = [r["type"] for r in srv.requests]
    assert types == [
        "create_session",
        "post_auth_message_response",
        "post_auth_message_response",
        "start_session",
    ], f"unexpected request sequence: {srv.requests!r}"
    assert srv.requests[1]["response"] == "my-secret"
    assert srv.requests[2]["response"] == "654321"


def test_escape_cancels_active_auth_and_allows_retry(greet_env):
    """Pressing Escape during an active PAM prompt sends cancel_session and allows a fresh login."""
    user = getpass.getuser()
    greet_env.write_session("swayward.desktop", name="Swayward", exec_cmd="/usr/bin/swayward")
    conf = greet_env.write_config(default_user=user, default_session="swayward.desktop")

    def handler(req, state):
        kind = req["type"]
        if kind == "create_session":
            state["attempt"] = state.get("attempt", 0) + 1
            return {
                "type": "auth_message",
                "auth_message_type": "secret",
                "auth_message": "Password:",
            }
        if kind == "post_auth_message_response":
            if state.get("attempt") == 1:
                return {
                    "type": "auth_message",
                    "auth_message_type": "visible",
                    "auth_message": "OTP:",
                }
            if req.get("response") == "fresh-pw":
                return {"type": "success"}
            return {
                "type": "error",
                "error_type": "auth_error",
                "description": "bad password",
            }
        if kind == "cancel_session":
            return {"type": "success"}
        if kind == "start_session":
            return {"type": "success"}
        return {"type": "error", "error_type": "error", "description": f"unexpected {kind}"}

    srv = greet_env.mock_greetd(handler)
    proc = greet_env.start_greeter(
        config=conf,
        args=("--shell", "layer"),
        greetd_sock=srv.sock_path,
    )

    greet_env.wtype("first-pw", "-k", "Return")
    # Logged by App::drain_greetd_events (src/app.rs); keep in sync.
    greet_env.wait_for_log("greetd event applied: prompt (visible)", proc=proc)

    # Press Escape to cancel the active PAM prompt.
    greet_env.wtype("-k", "Escape")
    # Logged by App::drain_greetd_events (src/app.rs); keep in sync.
    greet_env.wait_for_log("greetd event applied: cancelled", proc=proc)

    reqs_after_cancel = srv.wait_for(
        lambda reqs: any(r["type"] == "cancel_session" for r in reqs),
        timeout=5.0,
    )
    assert not any(r["type"] == "start_session" for r in reqs_after_cancel), (
        f"start_session must not be sent on cancel: {reqs_after_cancel!r}"
    )

    # Subsequent login must succeed on a fresh session.
    greet_env.wtype("fresh-pw", "-k", "Return")
    rc = proc.wait(timeout=10)
    assert rc == 0, f"expected exit 0 after cancel+retry, got {rc}\n{greet_env.log_text('greet.log')}"

    types = [r["type"] for r in srv.requests]
    assert types == [
        "create_session",
        "post_auth_message_response",
        "cancel_session",
        "create_session",
        "post_auth_message_response",
        "start_session",
    ], f"unexpected request sequence: {srv.requests!r}"


def test_preview_sigterm_clean_exit(greet_env):
    """--preview stays alive without GREETD_SOCK, exits 0 on SIGTERM, never writes state.kdl."""
    conf = greet_env.write_config()
    proc = greet_env.start_greeter(
        config=conf,
        args=("--preview", "--display", greet_env.display),
    )

    assert proc.poll() is None, f"preview exited early: rc={proc.poll()}"

    proc.send_signal(signal.SIGTERM)
    rc = proc.wait(timeout=5)
    assert rc == 0, (
        f"expected clean exit 0 on SIGTERM via calloop signal handler, got {rc}\n"
        f"{greet_env.log_text('greet.log')}"
    )
    assert not (greet_env.state_dir / "state.kdl").exists(), (
        "--preview must not write state.kdl"
    )


def test_preview_login_and_power_dry_run(greet_env):
    """--preview never writes state.kdl on login and never executes power overrides."""
    user = getpass.getuser()
    greet_env.write_session("swayward.desktop", name="Swayward", exec_cmd="/usr/bin/swayward")
    marker = greet_env.path("power-marker")
    conf = greet_env.write_config(
        default_user=user,
        default_session="swayward.desktop",
        extra_kdl=f"""
power {{
    position "bottom-center"
    actions "poweroff"
    confirm true
    poweroff {{
        confirm true
        command "touch" "{marker}"
    }}
}}
""",
    )
    proc = greet_env.start_greeter(
        config=conf,
        args=("--preview", "--display", greet_env.display),
    )

    # On 1280x720 (default_border none in sway.conf):
    # - Single power button in bottom-center is centered at x=640, y≈681.
    # - Input field in center is centered at (640, 360).
    with VirtualPointer(str(greet_env.dir), greet_env.display, 1280, 720) as ptr:
        # Logged by SeatHandler::new_capability (src/app.rs); keep in sync.
        greet_env.wait_for_log("seat capability added: pointer", proc=proc)

        # First click only arms confirmation; must not run or log dry-run yet.
        swaps_before = greet_env.log_text("greet.log").count("surface frame swapped:")
        ptr.click(640, 681)
        # Wait for the armed button redraw (logged by App::draw_all in src/app.rs; keep in sync).
        greet_env.wait_for_log("surface frame swapped:", count=swaps_before + 1, proc=proc)
        assert "Preview mode: would run" not in greet_env.log_text("greet.log"), (
            "first click on confirm=true power button must only arm confirmation"
        )
        assert not marker.exists(), "marker must not exist after first power click"

        # Second click triggers preview dry-run; must log dry-run and never touch marker.
        ptr.click(640, 681)
        # Logged by power::execute (src/power.rs); keep in sync.
        greet_env.wait_for_log("Preview mode: would run", proc=proc)
        assert not marker.exists(), "--preview must never execute power override command"

        # Focus input field and complete mock preview login.
        ptr.click(640, 360)

    greet_env.wtype("preview-ok", "-k", "Return")
    rc = proc.wait(timeout=10)
    assert rc == 0, f"expected exit 0 on preview login, got {rc}\n{greet_env.log_text('greet.log')}"
    assert not (greet_env.state_dir / "state.kdl").exists(), (
        "--preview must not write state.kdl even on successful login"
    )
    assert not marker.exists(), "--preview must never create power marker file"


def test_pointer_click_cycles_session(greet_env):
    """Clicking the session pill via headless sway pointer cycles the selected session."""
    user = getpass.getuser()
    greet_env.write_session("alpha.desktop", name="Alpha", exec_cmd="/usr/bin/alpha-wm")
    greet_env.write_session("beta.desktop", name="Beta", exec_cmd="/usr/bin/beta-wm")
    conf = greet_env.write_config(default_user=user, default_session="alpha.desktop")

    def handler(req, _state):
        kind = req["type"]
        if kind == "create_session":
            return {
                "type": "auth_message",
                "auth_message_type": "secret",
                "auth_message": "Password:",
            }
        if kind == "post_auth_message_response":
            return {"type": "success"}
        if kind == "start_session":
            return {"type": "success"}
        return {"type": "error", "error_type": "error", "description": f"unexpected {kind}"}

    srv = greet_env.mock_greetd(handler)
    proc = greet_env.start_greeter(
        config=conf,
        args=("--shell", "layer"),
        greetd_sock=srv.sock_path,
    )

    # On 1280x720 with halign=center, valign=center:
    # - session-selector at position (0, -220) is centered at (640, 360 - (-220)) = (640, 580).
    # - input-field at position (0, 0) is centered at (640, 360).
    with VirtualPointer(str(greet_env.dir), greet_env.display, 1280, 720) as ptr:
        # Logged by SeatHandler::new_capability (src/app.rs); keep in sync.
        greet_env.wait_for_log("seat capability added: pointer", proc=proc)

        swaps_before = greet_env.log_text("greet.log").count("surface frame swapped:")
        # Click opens the session dropdown; Down + Return picks Beta and returns focus to Input.
        ptr.click(640, 580)
        greet_env.wait_for_log("surface frame swapped:", count=swaps_before + 1, proc=proc)

    swaps_before = greet_env.log_text("greet.log").count("surface frame swapped:")
    greet_env.wtype("-k", "Down", "-k", "Return")
    greet_env.wait_for_log("surface frame swapped:", count=swaps_before + 1, proc=proc)

    greet_env.wtype("pw", "-k", "Return")

    rc = proc.wait(timeout=10)
    assert rc == 0, f"expected exit 0, got {rc}\n{greet_env.log_text('greet.log')}"

    start_reqs = [r for r in srv.requests if r["type"] == "start_session"]
    assert len(start_reqs) == 1, f"expected 1 start_session, got {srv.requests!r}"
    assert start_reqs[0]["cmd"] == ["/usr/bin/beta-wm"], (
        f"clicking session pill should have cycled alpha -> beta, got cmd={start_reqs[0]['cmd']!r}"
    )

    state_text = (greet_env.state_dir / "state.kdl").read_text()
    assert 'last-session "beta.desktop"' in state_text


def test_multi_output_focus_handoff_and_unplug(greet_env):
    """2-output sway: hover does not steal focus; click transfers control; unplug restores input."""
    user = getpass.getuser()
    second_output = greet_env.add_output(resolution="1280x720", pos_x=1280, pos_y=0)

    greet_env.write_session("alpha.desktop", name="Alpha", exec_cmd="/usr/bin/alpha-wm")
    greet_env.write_session("beta.desktop", name="Beta", exec_cmd="/usr/bin/beta-wm")
    conf = greet_env.write_config(default_user=user, default_session="alpha.desktop")

    def handler(req, _state):
        kind = req["type"]
        if kind == "create_session":
            return {
                "type": "auth_message",
                "auth_message_type": "secret",
                "auth_message": "Password:",
            }
        if kind == "post_auth_message_response":
            return {"type": "success"}
        if kind == "start_session":
            return {"type": "success"}
        return {"type": "error", "error_type": "error", "description": f"unexpected {kind}"}

    srv = greet_env.mock_greetd(handler)
    proc = greet_env.start_greeter(
        config=conf,
        args=("--shell", "layer"),
        greetd_sock=srv.sock_path,
        expected_outputs=2,
    )

    log = greet_env.log_text("greet.log")
    # Parse the two surface ids from the initial frame swaps and initial keyboard focus.
    # Logged by App::draw_surface and App::enter (src/app.rs); keep in sync.
    swapped_ids = list(dict.fromkeys(re.findall(r"surface frame swapped: id=(\d+)", log)))
    assert len(swapped_ids) == 2, f"expected 2 distinct output surfaces, got {swapped_ids}:\n{log}"
    enter_match = re.search(r"keyboard focus entered surface id=(\d+)", log)
    assert enter_match is not None, f"missing initial keyboard enter:\n{log}"
    initial_id = enter_match.group(1)
    other_id = next(sid for sid in swapped_ids if sid != initial_id)

    # Determine which half of the 2560x720 layout corresponds to the inactive output by hovering
    # the right half (1280..2560) first; HEADLESS-1 is at x=0..1280 and HEADLESS-2 at x=1280..2560.
    with VirtualPointer(str(greet_env.dir), greet_env.display, 2560, 720) as ptr:
        # Logged by SeatHandler::new_capability (src/app.rs); keep in sync.
        greet_env.wait_for_log("seat capability added: pointer", proc=proc)

        # Hover across the inactive output (HEADLESS-2 at x=1280..2560): must NOT move control.
        changes_before = greet_env.log_text("greet.log").count("active output changed:")
        ptr.move_abs(1920, 360)
        ptr.move_abs(1920, 580)
        time.sleep(0.05)
        log_after_hover = greet_env.log_text("greet.log")
        assert log_after_hover.count("active output changed:") == changes_before, (
            f"hovering inactive output must not switch active output:\n{log_after_hover}"
        )
        assert f"keyboard focus entered surface id={other_id}" not in log_after_hover, (
            f"hovering inactive output must not steal keyboard focus:\n{log_after_hover}"
        )

        # Click the inactive output (HEADLESS-2): must transfer keyboard + control ownership.
        ptr.click(1920, 360)
        # Logged by App::apply_active_change and App::enter (src/app.rs); keep in sync.
        greet_env.wait_for_log(
            f"active output changed: prev=Some({initial_id}) curr=Some({other_id})",
            proc=proc,
        )
        greet_env.wait_for_log(f"keyboard focus entered surface id={other_id}", proc=proc)

        # Click the session pill on HEADLESS-2 (1280 + 640, 580) to open its dropdown and pick Beta.
        swaps_before = greet_env.log_text("greet.log").count("surface frame swapped:")
        ptr.click(1920, 580)
        greet_env.wait_for_log("surface frame swapped:", count=swaps_before + 1, proc=proc)

    swaps_before = greet_env.log_text("greet.log").count("surface frame swapped:")
    greet_env.wtype("-k", "Down", "-k", "Return")
    greet_env.wait_for_log("surface frame swapped:", count=swaps_before + 1, proc=proc)

    # Unplug the currently active output (HEADLESS-2): input must return to HEADLESS-1.
    enters_initial_before = greet_env.log_text("greet.log").count(
        f"keyboard focus entered surface id={initial_id}"
    )
    greet_env.swaymsg("output", second_output, "unplug")
    # Logged by App::apply_active_change and App::enter (src/app.rs); keep in sync.
    greet_env.wait_for_log(
        f"active output changed: prev=Some({other_id}) curr=Some({initial_id})",
        proc=proc,
    )
    greet_env.wait_for_log(
        f"keyboard focus entered surface id={initial_id}",
        count=enters_initial_before + 1,
        proc=proc,
    )

    # Typing must now work on the remaining output and launch the beta session chosen on HEADLESS-2.
    greet_env.wtype("pw", "-k", "Return")
    rc = proc.wait(timeout=10)
    assert rc == 0, f"expected exit 0 after unplug, got {rc}\n{greet_env.log_text('greet.log')}"

    start_reqs = [r for r in srv.requests if r["type"] == "start_session"]
    assert len(start_reqs) == 1 and start_reqs[0]["cmd"] == ["/usr/bin/beta-wm"], (
        f"expected beta-wm from HEADLESS-2 click, got {srv.requests!r}"
    )


def test_visual_error_banner_and_otp_prompt(greet_env):
    """Headless grim capture verifies visible error banner and OTP prompt pixels change."""
    user = getpass.getuser()
    greet_env.write_session("swayward.desktop", name="Swayward", exec_cmd="/usr/bin/swayward")
    conf = greet_env.write_config(
        default_user=user,
        default_session="swayward.desktop",
        extra_kdl="""
background {
    color "#11111b"
}

label {
    text "$FAIL"
    font "Sans 16"
    color "#f38ba8"
    position 0 100
    halign "center"
    valign "center"
}

label {
    text "$PROMPT"
    font "Sans 16"
    color "#a6e3a1"
    position 0 -100
    halign "center"
    valign "center"
}
""",
    )

    def handler(req, state):
        kind = req["type"]
        if kind == "create_session":
            state["step"] = "password"
            return {
                "type": "auth_message",
                "auth_message_type": "secret",
                "auth_message": "Password:",
            }
        if kind == "post_auth_message_response":
            if state.get("step") == "password":
                if req.get("response") == "wrong-pw":
                    return {
                        "type": "error",
                        "error_type": "auth_error",
                        "description": "Authentication failure",
                    }
                if req.get("response") == "sys-err":
                    return {
                        "type": "error",
                        "error_type": "error",
                        "description": "PAM backend unavailable",
                    }
                state["step"] = "otp"
                return {
                    "type": "auth_message",
                    "auth_message_type": "visible",
                    "auth_message": "Enter OTP code:",
                }
            if state.get("step") == "otp" and req.get("response") == "654321":
                return {"type": "success"}
        if kind == "start_session":
            return {"type": "success"}
        return {"type": "error", "error_type": "error", "description": f"unexpected {kind}"}

    srv = greet_env.mock_greetd(handler)
    proc = greet_env.start_greeter(
        config=conf,
        args=("--shell", "layer"),
        greetd_sock=srv.sock_path,
    )

    w, h, baseline = greet_env.capture_ppm("HEADLESS-1")
    assert (w, h) == (1280, 720)
    banner_before = _crop_rgb(w, h, baseline, 440, 20, 840, 72)
    fail_before = _crop_rgb(w, h, baseline, 480, 230, 800, 290)
    prompt_before = _crop_rgb(w, h, baseline, 480, 430, 800, 490)
    assert _count_reddish_pixels(banner_before) == 0, (
        "baseline top-center banner region should have no error banner pixels"
    )

    # 1. Trigger auth_error (AuthFailed) and verify the $FAIL feedback region visibly changes.
    greet_env.wtype("wrong-pw", "-k", "Return")
    # Logged by App::drain_greetd_events after draw_all() (src/app.rs); keep in sync.
    greet_env.wait_for_log("greetd event applied: auth_failed", proc=proc)

    _, _, after_fail = greet_env.capture_ppm("HEADLESS-1")
    fail_after = _crop_rgb(w, h, after_fail, 480, 230, 800, 290)
    assert _count_changed_pixels(fail_before, fail_after) > 50, (
        "$FAIL label region did not visibly change after auth_error"
    )

    # 2. Trigger non-auth greetd error and verify the top-center error banner visibly renders.
    greet_env.wtype("sys-err", "-k", "Return")
    # Logged by App::drain_greetd_events after draw_all() (src/app.rs); keep in sync.
    greet_env.wait_for_log("greetd event applied: error", proc=proc)

    _, _, after_err = greet_env.capture_ppm("HEADLESS-1")
    banner_after = _crop_rgb(w, h, after_err, 440, 20, 840, 72)
    assert _count_changed_pixels(banner_before, banner_after) > 500, (
        "error banner region did not visibly change after greetd error"
    )
    assert _count_reddish_pixels(banner_after) > 500, (
        "error banner region did not render distinctive error banner palette"
    )

    # 3. Trigger visible OTP prompt and verify the $PROMPT label region visibly updates.
    greet_env.wtype("right-pw", "-k", "Return")
    # Logged by App::drain_greetd_events after draw_all() (src/app.rs); keep in sync.
    greet_env.wait_for_log("greetd event applied: prompt (visible)", proc=proc)

    _, _, after_otp = greet_env.capture_ppm("HEADLESS-1")
    prompt_after = _crop_rgb(w, h, after_otp, 480, 430, 800, 490)
    assert _count_changed_pixels(prompt_before, prompt_after) > 50, (
        "$PROMPT label region did not visibly change when visible OTP prompt arrived"
    )

    # Finish login cleanly.
    greet_env.wtype("654321", "-k", "Return")
    rc = proc.wait(timeout=10)
    assert rc == 0, f"expected exit 0 after OTP, got {rc}\n{greet_env.log_text('greet.log')}"


def test_malformed_config_renders_error_and_allows_login(greet_env):
    """Malformed config falls back to defaults, visibly renders its error banner, and still logs in."""
    greet_env.write_session("swayward.desktop", name="Swayward", exec_cmd="/usr/bin/swayward")
    bad_conf = greet_env.path("broken.kdl")
    bad_conf.write_text('general { fail-timeout-ms "not-a-number"; }\n')

    def handler(req, _state):
        kind = req["type"]
        if kind == "create_session":
            return {
                "type": "auth_message",
                "auth_message_type": "secret",
                "auth_message": "Password:",
            }
        if kind == "post_auth_message_response":
            return {"type": "success"}
        if kind == "start_session":
            return {"type": "success"}
        return {"type": "error", "error_type": "error", "description": f"unexpected {kind}"}

    srv = greet_env.mock_greetd(handler)
    # Pass XDG_DATA_DIRS pointing at greet_env.dir (which contains wayland-sessions/) so fallback
    # session discovery finds our test session even when /usr/share/wayland-sessions is absent.
    proc = greet_env.start_greeter(
        config=bad_conf,
        args=("--shell", "layer"),
        env={"XDG_DATA_DIRS": str(greet_env.dir)},
        greetd_sock=srv.sock_path,
    )

    w, h, frame = greet_env.capture_ppm("HEADLESS-1")
    assert (w, h) == (1280, 720)
    banner_region = _crop_rgb(w, h, frame, 360, 20, 920, 72)
    assert _count_reddish_pixels(banner_region) > 500, (
        "malformed config did not visibly render its top-center error banner"
    )

    greet_env.wtype("any-pw", "-k", "Return")
    rc = proc.wait(timeout=10)
    assert rc == 0, (
        f"malformed config must still allow login, got rc={rc}\n{greet_env.log_text('greet.log')}"
    )
    types = [r["type"] for r in srv.requests]
    assert types == [
        "create_session",
        "post_auth_message_response",
        "start_session",
    ], f"unexpected request sequence: {srv.requests!r}"
