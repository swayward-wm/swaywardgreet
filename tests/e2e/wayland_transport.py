"""Shared Wayland wire transport for the virtual input clients."""

import os
import socket
import struct
import time

# Upper bound for a single blocking recv on the Wayland socket, so a silent compositor fails
# the step instead of hanging pytest forever.
SOCKET_TIMEOUT = 10.0


def _wl_str(s: str) -> bytes:
    raw = s.encode("utf-8") + b"\x00"
    pad = (4 - (len(raw) % 4)) % 4
    return struct.pack("=I", len(raw)) + raw + (b"\x00" * pad)


def _msg(obj_id: int, opcode: int, payload: bytes = b"") -> bytes:
    size = 8 + len(payload)
    return struct.pack("=II", obj_id, (size << 16) | opcode) + payload


class WaylandTransport:
    def __init__(self, runtime_dir: str, display: str):
        self._t0 = time.monotonic()
        self._sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self._sock.settimeout(SOCKET_TIMEOUT)
        self._sock.connect(os.path.join(runtime_dir, display))
        self._next_id = 4

        # wl_display(1).get_registry(opcode=1, new_id=2) + sync(opcode=0, new_id=3)
        self._sock.sendall(_msg(1, 1, struct.pack("=I", 2)))
        self._sock.sendall(_msg(1, 0, struct.pack("=I", 3)))

    def _alloc_id(self) -> int:
        oid = self._next_id
        self._next_id += 1
        return oid

    def _now_ms(self) -> int:
        return int((time.monotonic() - self._t0) * 1000) & 0xFFFFFFFF

    def _roundtrip(self) -> None:
        """Block until the compositor answers wl_display.sync.

        Raises RuntimeError on disconnect or timeout: a lost compositor must never be reported
        as a successfully delivered input event.
        """
        cb_id = self._alloc_id()
        self._sock.sendall(_msg(1, 0, struct.pack("=I", cb_id)))
        deadline = time.monotonic() + SOCKET_TIMEOUT
        timeout_msg = f"Wayland input: no wl_display.sync reply within {SOCKET_TIMEOUT}s"

        def recv_before_deadline():
            # Bound each recv by the overall deadline even if unrelated events keep arriving.
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise RuntimeError(timeout_msg)
            try:
                self._sock.settimeout(remaining)
                return self._sock.recv(4096)
            except TimeoutError as exc:
                raise RuntimeError(timeout_msg) from exc
            finally:
                self._sock.settimeout(SOCKET_TIMEOUT)

        for obj, op, _ in self._read_events(recv_before_deadline):
            if obj == cb_id and op == 0:
                return
        raise RuntimeError(
            "Wayland input: compositor closed the Wayland socket before "
            "acknowledging the input event"
        )

    def _registry_globals(self):
        for obj, op, body in self._read_events(lambda: self._sock.recv(4096)):
            if obj == 3 and op == 0:
                return
            if obj == 2 and op == 0:
                name, slen = struct.unpack("=II", body[:8])
                iface = body[8 : 8 + slen - 1].decode("utf-8", errors="replace")
                yield name, iface

    @staticmethod
    def _read_events(recv):
        buf = b""
        while chunk := recv():
            buf += chunk
            while len(buf) >= 8:
                obj, sz_op = struct.unpack("=II", buf[:8])
                sz, op = sz_op >> 16, sz_op & 0xFFFF
                if len(buf) < sz:
                    break
                body, buf = buf[8:sz], buf[sz:]
                yield obj, op, body

    def close(self) -> None:
        try:
            self._sock.close()
        except OSError:
            pass

    def __enter__(self):
        return self

    def __exit__(self, *_exc):
        self.close()
