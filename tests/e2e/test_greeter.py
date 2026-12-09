"""Headless Wayland end-to-end tests for swaywardgreet."""

import getpass
import signal
import time

from conftest import poll
from virtual_pointer import VirtualPointer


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
    """AuthError keeps greeter alive; second submit opens a fresh create_session and succeeds."""
    user = getpass.getuser()
    greet_env.write_session("swayward.desktop", name="Swayward", exec_cmd="/usr/bin/swayward")
    conf = greet_env.write_config(default_user=user, default_session="swayward.desktop")

    def handler(req, state):
        kind = req["type"]
        if kind == "create_session":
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
        if kind == "start_session":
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
    srv.wait_for(lambda reqs: len(reqs) >= 2, timeout=10.0)
    # Give UI time to receive AuthError and reset to idle.
    time.sleep(0.25)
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
        "create_session",
        "post_auth_message_response",
        "start_session",
    ], f"unexpected request sequence: {srv.requests!r}"
    assert srv.requests[1]["response"] == "wrong-pw"
    assert srv.requests[3]["response"] == "right-pw"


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
    # Wait until mock greetd has received the password and replied with the Visible OTP prompt.
    srv.wait_for(
        lambda reqs: sum(1 for r in reqs if r["type"] == "post_auth_message_response") >= 1,
        timeout=10.0,
    )
    time.sleep(0.25)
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


def test_preview_sigterm_clean_exit(greet_env):
    """--preview stays alive without GREETD_SOCK, exits 0 on SIGTERM, never writes state.kdl."""
    conf = greet_env.write_config()
    proc = greet_env.start_greeter(
        config=conf,
        args=("--preview", "--display", greet_env.display),
    )

    time.sleep(0.2)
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
        assert poll(
            lambda: "seat capability added: pointer" in greet_env.log_text("greet.log"),
            timeout=5.0,
        ), f"greeter never bound wl_pointer:\n{greet_env.log_text('greet.log')}"

        ptr.click(640, 580)
        time.sleep(0.1)

        # Return focus to the input field by clicking it.
        ptr.click(640, 360)
        time.sleep(0.1)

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
