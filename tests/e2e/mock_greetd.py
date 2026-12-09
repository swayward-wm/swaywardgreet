"""In-process mock greetd Unix socket server implementing greetd_ipc framing."""

import json
import os
import socket
import struct
import threading
from pathlib import Path


def _recv_exact(conn: socket.socket, n: int) -> bytes | None:
    buf = bytearray()
    while len(buf) < n:
        try:
            chunk = conn.recv(n - len(buf))
        except socket.timeout:
            continue
        except OSError:
            return None
        if not chunk:
            return None
        buf.extend(chunk)
    return bytes(buf)


def read_frame(conn: socket.socket) -> dict | None:
    """Read one greetd_ipc 4-byte native-endian length-prefixed JSON message."""
    header = _recv_exact(conn, 4)
    if header is None:
        return None
    (length,) = struct.unpack("=I", header)
    payload = _recv_exact(conn, length)
    if payload is None:
        return None
    return json.loads(payload.decode("utf-8"))


def write_frame(conn: socket.socket, msg: dict) -> None:
    """Write one greetd_ipc 4-byte native-endian length-prefixed JSON message."""
    payload = json.dumps(msg).encode("utf-8")
    conn.sendall(struct.pack("=I", len(payload)) + payload)


class MockGreetdServer:
    """Threaded mock greetd IPC server on a Unix domain socket."""

    def __init__(self, sock_path: Path, handler):
        self.sock_path = Path(sock_path)
        self.handler = handler
        self.requests: list[dict] = []
        self.responses: list[dict] = []
        self.disconnects: int = 0
        self._lock = threading.Lock()
        self._cond = threading.Condition(self._lock)
        self._stop = threading.Event()
        self._conns: list[socket.socket] = []

        if self.sock_path.exists():
            self.sock_path.unlink()
        self._srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self._srv.bind(str(self.sock_path))
        self._srv.listen(8)
        self._srv.settimeout(0.1)
        self._thread = threading.Thread(target=self._serve, name="mock-greetd", daemon=True)
        self._thread.start()

    def _serve(self) -> None:
        state: dict = {}
        while not self._stop.is_set():
            try:
                conn, _ = self._srv.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            conn.settimeout(0.2)
            with self._lock:
                self._conns.append(conn)
            try:
                while not self._stop.is_set():
                    req = read_frame(conn)
                    if req is None:
                        break
                    with self._cond:
                        self.requests.append(req)
                        self._cond.notify_all()
                    resp = self.handler(req, state)
                    if resp is None:
                        break
                    try:
                        write_frame(conn, resp)
                    except OSError:
                        break
                    with self._cond:
                        self.responses.append(resp)
                        self._cond.notify_all()
            finally:
                try:
                    conn.close()
                except OSError:
                    pass
                with self._cond:
                    self.disconnects += 1
                    self._cond.notify_all()

    def wait_for(self, predicate, timeout: float = 10.0) -> list[dict]:
        """Wait until `predicate(list(self.requests))` is truthy, returning the requests."""
        with self._cond:
            ok = self._cond.wait_for(lambda: predicate(list(self.requests)), timeout=timeout)
            reqs = list(self.requests)
        if not ok:
            raise AssertionError(
                f"timed out after {timeout:.1f}s waiting for greetd requests; got: {reqs!r}"
            )
        return reqs

    def wait_for_response(self, predicate, timeout: float = 10.0) -> list[dict]:
        """Wait until `predicate(list(self.responses))` is truthy (recorded after write_frame)."""
        with self._cond:
            ok = self._cond.wait_for(lambda: predicate(list(self.responses)), timeout=timeout)
            resps = list(self.responses)
        if not ok:
            raise AssertionError(
                f"timed out after {timeout:.1f}s waiting for greetd responses; got: {resps!r}"
            )
        return resps

    def close(self) -> None:
        self._stop.set()
        try:
            self._srv.close()
        except OSError:
            pass
        with self._lock:
            conns = list(self._conns)
        for conn in conns:
            try:
                conn.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
            try:
                conn.close()
            except OSError:
                pass
        self._thread.join(timeout=3.0)
        try:
            if self.sock_path.exists():
                os.unlink(self.sock_path)
        except OSError:
            pass

    def __enter__(self):
        return self

    def __exit__(self, *_exc):
        self.close()
