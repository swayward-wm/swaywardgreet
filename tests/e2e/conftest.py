"""Headless Wayland (sway) + mock greetd fixtures for swaywardgreet e2e tests."""

import getpass
import json
import os
import shutil
import signal
import subprocess
import tempfile
import time
from pathlib import Path

import pytest

from mock_greetd import MockGreetdServer
from virtual_keyboard import VirtualKeyboard

ROOT = Path(__file__).resolve().parents[2]
DIR_PREFIX = "swg-e2e."
FOREIGN_ENV = (
    "XDG_RUNTIME_DIR",
    "WAYLAND_DISPLAY",
    "WAYLAND_SOCKET",
    "SWAYSOCK",
    "DISPLAY",
    "GREETD_SOCK",
    "SWAYWARDGREET_CONFIG",
)


def pytest_addoption(parser):
    parser.addoption(
        "--swaywardgreet",
        help="Path to the swaywardgreet binary (default: $SWAYWARDGREET or target/debug/swaywardgreet)",
    )
    parser.addoption(
        "--keep-logs",
        metavar="DIR",
        help="Copy each test's logs to DIR/<test>/",
    )


def pytest_configure(config):
    for sig in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, _interrupt)


def _interrupt(signum, _frame):
    raise KeyboardInterrupt(f"signal {signum}")


def poll(cond, timeout: float = 5.0, interval: float = 0.05):
    deadline = time.monotonic() + timeout
    while True:
        val = cond()
        if val or time.monotonic() >= deadline:
            return val
        time.sleep(interval)


@pytest.fixture(scope="session")
def binary(request) -> Path:
    path = Path(
        request.config.getoption("--swaywardgreet")
        or os.environ.get("SWAYWARDGREET")
        or ROOT / "target/debug/swaywardgreet"
    ).resolve()
    if not path.is_file():
        pytest.fail(f"{path} does not exist: run cargo build first", pytrace=False)
    return path


class GreetEnv:
    """Isolated headless sway + temp sessions/state dirs + mock greetd helper."""

    def __init__(self, binary: Path, resolution: str = "1280x720"):
        self.binary = str(binary)
        self.dir = Path(tempfile.mkdtemp(prefix=DIR_PREFIX, dir="/tmp"))
        self.sessions_dir = self.dir / "wayland-sessions"
        self.sessions_dir.mkdir()
        self.state_dir = self.dir / "state"
        self.procs: list[subprocess.Popen] = []
        self.servers: list[MockGreetdServer] = []
        self.sway: subprocess.Popen | None = None
        self.keyboard: VirtualKeyboard | None = None

        env = {k: v for k, v in os.environ.items() if k not in FOREIGN_ENV}
        env["XDG_RUNTIME_DIR"] = str(self.dir)
        env["XDG_CONFIG_HOME"] = str(self.dir / "config-home")
        # Force Mesa software rendering inside headless sway so EGL/GLES2 works without GPU access.
        env["LIBGL_ALWAYS_SOFTWARE"] = "1"
        self.env = env

        try:
            self._start_sway(resolution)
            self.keyboard = VirtualKeyboard(str(self.dir), self.display)
        except BaseException:
            self.close()
            raise

    def _start_sway(self, resolution: str) -> None:
        conf = self.dir / "sway.conf"
        conf.write_text(
            f"default_border none\noutput HEADLESS-1 resolution {resolution} position 0 0\n"
        )
        self.sway = self.spawn(
            ["sway", "-c", str(conf)],
            log="sway.log",
            env={
                "WLR_BACKENDS": "headless",
                "WLR_LIBINPUT_NO_DEVICES": "1",
                "WLR_RENDERER": "pixman",
            },
        )

        def wayland_socket():
            names = sorted(p.name for p in self.dir.glob("wayland-*") if p.name[8:].isdigit())
            return names[0] if names else None

        display = poll(wayland_socket, timeout=10.0)
        if not display:
            raise RuntimeError(f"headless sway did not start:\n{self.log_text('sway.log')}")
        self.env["WAYLAND_DISPLAY"] = display
        self.display = display

        def ipc_ready():
            socks = sorted(self.dir.glob("sway-ipc.*.sock"))
            if not socks:
                return None
            sock = socks[0]
            res = self.run(["swaymsg", "--socket", str(sock), "-t", "get_outputs"], check=False)
            return sock if res.returncode == 0 else None

        ipc_sock = poll(ipc_ready, timeout=10.0)
        if not ipc_sock:
            raise RuntimeError(f"headless sway IPC did not become ready:\n{self.log_text('sway.log')}")
        self.ipc_sock = ipc_sock

    def path(self, name: str) -> Path:
        return self.dir / name

    def log_text(self, name: str) -> str:
        try:
            return self.path(name).read_text(errors="replace")
        except OSError:
            return ""

    def spawn(self, argv, log: str | None = None, env: dict | None = None) -> subprocess.Popen:
        full_env = dict(self.env, **(env or {}))
        out = open(self.path(log), "ab") if log else subprocess.DEVNULL
        try:
            proc = subprocess.Popen(
                [str(a) for a in argv],
                env=full_env,
                stdin=subprocess.DEVNULL,
                stdout=out,
                stderr=subprocess.STDOUT,
                start_new_session=True,
            )
        finally:
            if log:
                out.close()
        self.procs.append(proc)
        return proc

    def run(self, argv, timeout: float = 10.0, check: bool = True) -> subprocess.CompletedProcess:
        return subprocess.run(
            [str(a) for a in argv],
            env=self.env,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            timeout=timeout,
            check=check,
        )

    def swaymsg(self, *args: str) -> str:
        assert self.sway is not None
        res = self.run(["swaymsg", "--socket", str(self.ipc_sock), *args])
        return res.stdout.decode()

    def add_output(self, resolution: str = "1280x720", pos_x: int = 1280, pos_y: int = 0) -> str:
        """Create and position an additional headless sway output, returning its name."""
        before = {o["name"] for o in json.loads(self.swaymsg("-t", "get_outputs"))}
        self.swaymsg("create_output")

        def find_new():
            outputs = json.loads(self.swaymsg("-t", "get_outputs"))
            for o in outputs:
                if o["name"] not in before:
                    return o["name"]
            return None

        name = poll(find_new, timeout=5.0)
        if not name:
            raise RuntimeError("sway did not create a new headless output")
        self.swaymsg("output", name, "resolution", resolution, "position", str(pos_x), str(pos_y))
        return name

    def capture_ppm(self, output: str | None = None) -> tuple[int, int, bytes]:
        """Capture a headless sway frame via grim as raw RGB (width, height, rgb_bytes)."""
        argv = ["grim", "-t", "ppm"]
        if output is not None:
            argv += ["-o", output]
        argv.append("-")
        res = self.run(argv)
        data = res.stdout
        # Parse binary PPM (P6): magic, width, height, maxval (skipping any # comments).
        idx = 0
        tokens: list[bytes] = []
        while len(tokens) < 4:
            while idx < len(data) and data[idx : idx + 1] in b" \t\r\n":
                idx += 1
            if data[idx : idx + 1] == b"#":
                idx = data.index(b"\n", idx) + 1
                continue
            end = idx
            while end < len(data) and data[end : end + 1] not in b" \t\r\n":
                end += 1
            tokens.append(data[idx:end])
            idx = end
        # Single whitespace byte separates maxval from raw RGB payload.
        idx += 1
        assert tokens[0] == b"P6", f"unexpected PPM magic: {tokens[0]!r}"
        w, h, maxval = int(tokens[1]), int(tokens[2]), int(tokens[3])
        assert maxval == 255, f"unexpected PPM maxval: {maxval}"
        rgb = data[idx:]
        assert len(rgb) == w * h * 3, f"expected {w * h * 3} RGB bytes, got {len(rgb)}"
        return w, h, rgb

    def wtype(self, *args: str) -> None:
        """Send text and/or `-k <KeyName>` strokes over the persistent virtual keyboard."""
        assert self.keyboard is not None
        i = 0
        while i < len(args):
            if args[i] == "-k":
                self.keyboard.tap_key(args[i + 1])
                i += 2
            else:
                self.keyboard.type_text(args[i])
                i += 1

    def wait_for_log(
        self,
        marker: str,
        *,
        log: str = "greet.log",
        count: int = 1,
        timeout: float = 10.0,
        proc: subprocess.Popen | None = None,
    ) -> str:
        """Poll until `marker` appears at least `count` times in `log`."""

        def check():
            # Check the log before liveness, and re-read it after an observed exit: a process
            # can write the marker and exit between two polls.
            if self.log_text(log).count(marker) >= count:
                return "found"
            if proc is not None and proc.poll() is not None:
                return "found" if self.log_text(log).count(marker) >= count else "exited"
            return None

        state = poll(check, timeout=timeout)
        text = self.log_text(log)
        if state != "found" and text.count(marker) >= count:
            state = "found"
        if state != "found":
            rc = proc.poll() if proc is not None else None
            raise AssertionError(
                f"did not observe {marker!r} x{count} in {log} "
                f"(state={state}, rc={rc}, count={text.count(marker)}):\n{text}"
            )
        return text

    def write_session(
        self,
        filename: str,
        name: str,
        exec_cmd: str,
        desktop_names: str | None = None,
    ) -> Path:
        lines = [
            "[Desktop Entry]",
            "Type=Application",
            f"Name={name}",
            f"Exec={exec_cmd}",
        ]
        if desktop_names:
            lines.append(f"DesktopNames={desktop_names}")
        p = self.sessions_dir / filename
        p.write_text("\n".join(lines) + "\n")
        return p

    def write_config(
        self,
        *,
        default_user: str | None = None,
        default_session: str | None = None,
        extra_kdl: str = "",
    ) -> Path:
        user_val = default_user or getpass.getuser()
        session_default_line = f'    default "{default_session}"\n' if default_session else ""
        kdl = f"""general {{
    hide-cursor false
    eager-session false
    fail-timeout-ms 500
    clear-input-after-ms 10000
}}

user {{
    default "{user_val}"
    remember-last true
    show-users true
    allow-manual true
}}

session {{
{session_default_line}    remember-last true
    wayland-dirs "{self.sessions_dir}"
}}

user-selector {{
    position 0 -180
    halign "center"
    valign "center"
    font "Sans 13"
    rounding 12
    padding 8
}}

session-selector {{
    position 0 -220
    halign "center"
    valign "center"
    font "Sans 13"
    rounding 12
    padding 8
}}

input-field {{
    size 260 44
    position 0 0
    halign "center"
    valign "center"
    fade-on-empty false
}}
{extra_kdl}
"""
        conf = self.path("config.kdl")
        conf.write_text(kdl)
        return conf

    def mock_greetd(self, handler) -> MockGreetdServer:
        srv = MockGreetdServer(self.path("greetd.sock"), handler)
        self.servers.append(srv)
        return srv

    def start_greeter(
        self,
        *,
        config: Path | None = None,
        args: tuple[str, ...] = (),
        env: dict | None = None,
        greetd_sock: Path | None = None,
        log: str = "greet.log",
        ready_timeout: float = 10.0,
        expected_outputs: int = 1,
    ) -> subprocess.Popen:
        argv = [
            self.binary,
            "-v",
            "--no-fade-in",
            "--state-dir",
            str(self.state_dir),
        ]
        if config is not None:
            argv += ["-c", str(config)]
        argv += list(args)

        proc_env = dict(env or {})
        if greetd_sock is not None:
            proc_env["GREETD_SOCK"] = str(greetd_sock)

        proc = self.spawn(argv, log=log, env=proc_env)

        def is_ready():
            if proc.poll() is not None:
                return "exited"
            text = self.log_text(log)
            # Wait for client-observed first EGL swap on each output, keymap receipt, and
            # compositor-granted keyboard focus (proving the surface is mapped and ready for keys).
            # Logged by App::draw_surface/draw_all, App::update_keymap, and App::enter
            # (src/app.rs); keep in sync.
            if (
                text.count("surface frame swapped:") >= expected_outputs
                and "keymap layouts:" in text
                and "keyboard focus entered surface" in text
            ):
                return "ready"
            return None

        state = poll(is_ready, timeout=ready_timeout)
        if state != "ready":
            raise RuntimeError(
                f"swaywardgreet did not become ready (state={state}, rc={proc.poll()}):\n"
                f"--- {log} ---\n{self.log_text(log)}\n"
                f"--- sway.log ---\n{self.log_text('sway.log')}"
            )
        return proc

    def close(self) -> None:
        if self.keyboard is not None:
            self.keyboard.close()
            self.keyboard = None

        for srv in self.servers:
            srv.close()
        self.servers.clear()

        for proc in [p for p in self.procs if p is not self.sway]:
            _terminate(proc)
        if self.sway is not None:
            _terminate(self.sway)
            self.sway = None
        self.procs.clear()

        if self.dir.parent == Path("/tmp") and self.dir.name.startswith(DIR_PREFIX):
            shutil.rmtree(self.dir, ignore_errors=True)


def _terminate(proc: subprocess.Popen) -> None:
    if proc.poll() is not None:
        return
    try:
        os.killpg(proc.pid, signal.SIGTERM)
    except OSError:
        pass
    try:
        proc.wait(timeout=3.0)
    except subprocess.TimeoutExpired:
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except OSError:
            pass
        try:
            proc.wait(timeout=2.0)
        except subprocess.TimeoutExpired:
            pass


@pytest.fixture
def greet_env(binary, request):
    env = GreetEnv(binary)
    try:
        yield env
    finally:
        try:
            keep = request.config.getoption("--keep-logs")
            if keep:
                dest = Path(keep) / request.node.name
                dest.mkdir(parents=True, exist_ok=True)
                for log in env.dir.glob("*.log"):
                    shutil.copy(log, dest)
        finally:
            env.close()


@pytest.hookimpl(wrapper=True)
def pytest_runtest_makereport(item, call):
    report = yield
    env = getattr(item, "funcargs", {}).get("greet_env")
    if report.failed and isinstance(env, GreetEnv) and env.dir.exists():
        for log in sorted(env.dir.glob("*.log")):
            report.sections.append((f"log {log.name}", env.log_text(log.name)))
    return report
