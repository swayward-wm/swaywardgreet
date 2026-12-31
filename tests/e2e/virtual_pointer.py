"""Minimal pure-Python zwlr_virtual_pointer_v1 client for headless Wayland e2e tests."""

import struct
import time

from wayland_transport import WaylandTransport, _msg, _wl_str

BTN_LEFT = 0x110  # linux/input-event-codes.h


class VirtualPointer(WaylandTransport):
    """Connects to a Wayland compositor and drives a zwlr_virtual_pointer_v1 device."""

    def __init__(self, runtime_dir: str, display: str, width: int = 1280, height: int = 720):
        self.width = width
        self.height = height
        super().__init__(runtime_dir, display)

        mgr_name = None
        for name, iface in self._registry_globals():
            if iface == "zwlr_virtual_pointer_manager_v1":
                mgr_name = name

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
