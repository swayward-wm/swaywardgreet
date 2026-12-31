"""Minimal pure-Python zwlr_virtual_pointer_v1 client for headless Wayland e2e tests."""

import os
import socket
import struct
import time

BTN_LEFT = 0x110  # linux/input-event-codes.h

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


class VirtualPointer:
    """Connects to a Wayland compositor and drives a zwlr_virtual_pointer_v1 device."""

    def __init__(self, runtime_dir: str, display: str, width: int = 1280, height: int = 720):
        self.width = width
        self.height = height
        self._t0 = time.monotonic()
        self._sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self._sock.settimeout(SOCKET_TIMEOUT)
        self._sock.connect(os.path.join(runtime_dir, display))
        self._next_id = 4

        # wl_display(1).get_registry(opcode=1, new_id=2) + sync(opcode=0, new_id=3)
        self._sock.sendall(_msg(1, 1, struct.pack("=I", 2)))
        self._sock.sendall(_msg(1, 0, struct.pack("=I", 3)))

        mgr_name = None
        buf = b""
        done = False
        while not done:
            chunk = self._sock.recv(4096)
            if not chunk:
                break
            buf += chunk
            while len(buf) >= 8:
                obj, sz_op = struct.unpack("=II", buf[:8])
                sz, op = sz_op >> 16, sz_op & 0xFFFF
                if len(buf) < sz:
                    break
                body, buf = buf[8:sz], buf[sz:]
                if obj == 2 and op == 0:
                    name, slen = struct.unpack("=II", body[:8])
                    iface = body[8 : 8 + slen - 1].decode("utf-8", errors="replace")
                    if iface == "zwlr_virtual_pointer_manager_v1":
                        mgr_name = name
                elif obj == 3 and op == 0:
                    done = True

        if mgr_name is None:
            self.close()
            raise RuntimeError("compositor does not advertise zwlr_virtual_pointer_manager_v1")

        self._mgr_id = self._alloc_id()
        self._ptr_id = self._alloc_id()

        # wl_registry(2).bind(opcode=0, name, interface, version=1, new_id)
        bind_payload = (
            struct.pack("=I", mgr_name)
            + _wl_str("zwlr_virtual_pointer_manager_v1")
            + struct.pack("=II", 1, self._mgr_id)
        )
        self._sock.sendall(_msg(2, 0, bind_payload))

        # zwlr_virtual_pointer_manager_v1.create_virtual_pointer(opcode=0, seat=0, new_id)
        self._sock.sendall(_msg(self._mgr_id, 0, struct.pack("=II", 0, self._ptr_id)))
        self._roundtrip()

    def _alloc_id(self) -> int:
        oid = self._next_id
        self._next_id += 1
        return oid

    def _now_ms(self) -> int:
        return int((time.monotonic() - self._t0) * 1000) & 0xFFFFFFFF

    def _roundtrip(self) -> None:
        """Block until the compositor answers wl_display.sync.

        Raises RuntimeError on disconnect or timeout: a lost compositor must never be reported
        as a successfully delivered pointer event.
        """
        cb_id = self._alloc_id()
        self._sock.sendall(_msg(1, 0, struct.pack("=I", cb_id)))
        buf = b""
        deadline = time.monotonic() + SOCKET_TIMEOUT
        while True:
            # Bound every recv by the time left on the overall deadline, so a compositor that
            # dribbles unrelated events can never stretch the wait past SOCKET_TIMEOUT.
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise RuntimeError(
                    f"virtual pointer: no wl_display.sync reply within {SOCKET_TIMEOUT}s"
                )
            try:
                self._sock.settimeout(remaining)
                chunk = self._sock.recv(4096)
            except TimeoutError as exc:
                raise RuntimeError(
                    f"virtual pointer: no wl_display.sync reply within {SOCKET_TIMEOUT}s"
                ) from exc
            finally:
                self._sock.settimeout(SOCKET_TIMEOUT)
            if not chunk:
                raise RuntimeError(
                    "virtual pointer: compositor closed the Wayland socket before "
                    "acknowledging the pointer event"
                )
            buf += chunk
            while len(buf) >= 8:
                obj, sz_op = struct.unpack("=II", buf[:8])
                sz, op = sz_op >> 16, sz_op & 0xFFFF
                if len(buf) < sz:
                    break
                buf = buf[sz:]
                if obj == cb_id and op == 0:
                    return

    def move_abs(self, x: int, y: int) -> None:
        # motion_absolute(opcode=1, time, x, y, x_extent, y_extent) + frame(opcode=4)
        self._sock.sendall(
            _msg(
                self._ptr_id,
                1,
                struct.pack("=IIIII", self._now_ms(), x, y, self.width, self.height),
            )
            + _msg(self._ptr_id, 4)
        )
        self._roundtrip()

    def click(self, x: int, y: int, button: int = BTN_LEFT) -> None:
        self.move_abs(x, y)
        # button(opcode=2, time, button, state=1) + frame(opcode=4)
        self._sock.sendall(
            _msg(self._ptr_id, 2, struct.pack("=III", self._now_ms(), button, 1))
            + _msg(self._ptr_id, 4)
        )
        self._roundtrip()
        time.sleep(0.03)
        # button(opcode=2, time, button, state=0) + frame(opcode=4)
        self._sock.sendall(
            _msg(self._ptr_id, 2, struct.pack("=III", self._now_ms(), button, 0))
            + _msg(self._ptr_id, 4)
        )
        self._roundtrip()

    def close(self) -> None:
        try:
            self._sock.close()
        except OSError:
            pass

    def __enter__(self):
        return self

    def __exit__(self, *_exc):
        self.close()
