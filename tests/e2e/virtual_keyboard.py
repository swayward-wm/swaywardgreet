"""Minimal pure-Python zwp_virtual_keyboard_v1 client for headless Wayland e2e tests."""

import os
import socket
import struct
import time

# Linux input-event-codes.h evdev keycodes (XKB keycode = evdev + 8).
# Upper bound for a single blocking recv on the Wayland socket, so a silent compositor fails
# the step instead of hanging pytest forever.
SOCKET_TIMEOUT = 10.0

KEY_ESC = 1
KEY_1 = 2
KEY_2 = 3
KEY_3 = 4
KEY_4 = 5
KEY_5 = 6
KEY_6 = 7
KEY_7 = 8
KEY_8 = 9
KEY_9 = 10
KEY_0 = 11
KEY_MINUS = 12
KEY_EQUAL = 13
KEY_BACKSPACE = 14
KEY_TAB = 15
KEY_Q = 16
KEY_W = 17
KEY_E = 18
KEY_R = 19
KEY_T = 20
KEY_Y = 21
KEY_U = 22
KEY_I = 23
KEY_O = 24
KEY_P = 25
KEY_ENTER = 28
KEY_A = 30
KEY_S = 31
KEY_D = 32
KEY_F = 33
KEY_G = 34
KEY_H = 35
KEY_J = 36
KEY_K = 37
KEY_L = 38
KEY_LEFTSHIFT = 42
KEY_Z = 44
KEY_X = 45
KEY_C = 46
KEY_V = 47
KEY_B = 48
KEY_N = 49
KEY_M = 50
KEY_DOT = 52
KEY_SLASH = 53
KEY_SPACE = 57
KEY_F2 = 60
KEY_F3 = 61
KEY_F10 = 68
KEY_UP = 103
KEY_LEFT = 105
KEY_RIGHT = 106
KEY_DOWN = 108

SHIFT_MASK = 1

# Map named keys to evdev keycodes.
NAMED_KEYS: dict[str, int] = {
    "Escape": KEY_ESC,
    "Return": KEY_ENTER,
    "BackSpace": KEY_BACKSPACE,
    "Tab": KEY_TAB,
    "space": KEY_SPACE,
    "F2": KEY_F2,
    "F3": KEY_F3,
    "F10": KEY_F10,
    "Up": KEY_UP,
    "Left": KEY_LEFT,
    "Right": KEY_RIGHT,
    "Down": KEY_DOWN,
}

# Map ASCII characters to (evdev_keycode, shifted).
CHAR_MAP: dict[str, tuple[int, bool]] = {
    "1": (KEY_1, False),
    "2": (KEY_2, False),
    "3": (KEY_3, False),
    "4": (KEY_4, False),
    "5": (KEY_5, False),
    "6": (KEY_6, False),
    "7": (KEY_7, False),
    "8": (KEY_8, False),
    "9": (KEY_9, False),
    "0": (KEY_0, False),
    "-": (KEY_MINUS, False),
    "_": (KEY_MINUS, True),
    "=": (KEY_EQUAL, False),
    ".": (KEY_DOT, False),
    "/": (KEY_SLASH, False),
    " ": (KEY_SPACE, False),
    "q": (KEY_Q, False),
    "w": (KEY_W, False),
    "e": (KEY_E, False),
    "r": (KEY_R, False),
    "t": (KEY_T, False),
    "y": (KEY_Y, False),
    "u": (KEY_U, False),
    "i": (KEY_I, False),
    "o": (KEY_O, False),
    "p": (KEY_P, False),
    "a": (KEY_A, False),
    "s": (KEY_S, False),
    "d": (KEY_D, False),
    "f": (KEY_F, False),
    "g": (KEY_G, False),
    "h": (KEY_H, False),
    "j": (KEY_J, False),
    "k": (KEY_K, False),
    "l": (KEY_L, False),
    "z": (KEY_Z, False),
    "x": (KEY_X, False),
    "c": (KEY_C, False),
    "v": (KEY_V, False),
    "b": (KEY_B, False),
    "n": (KEY_N, False),
    "m": (KEY_M, False),
}
for _ch in "qwertyuiopasdfghjklzxcvbnm":
    CHAR_MAP[_ch.upper()] = (CHAR_MAP[_ch][0], True)

# Minimal self-contained XKB v1 US QWERTY keymap (XKB keycode = evdev + 8).
_XKB_KEYMAP = """xkb_keymap {
xkb_keycodes "evdev" {
    minimum = 8;
    maximum = 255;
    <ESC>  = 9;
    <AE01> = 10; <AE02> = 11; <AE03> = 12; <AE04> = 13; <AE05> = 14;
    <AE06> = 15; <AE07> = 16; <AE08> = 17; <AE09> = 18; <AE10> = 19;
    <AE11> = 20; <AE12> = 21; <BKSP> = 22; <TAB>  = 23;
    <AD01> = 24; <AD02> = 25; <AD03> = 26; <AD04> = 27; <AD05> = 28;
    <AD06> = 29; <AD07> = 30; <AD08> = 31; <AD09> = 32; <AD10> = 33;
    <RTRN> = 36;
    <AC01> = 38; <AC02> = 39; <AC03> = 40; <AC04> = 41; <AC05> = 42;
    <AC06> = 43; <AC07> = 44; <AC08> = 45; <AC09> = 46;
    <LFSH> = 50;
    <AB01> = 52; <AB02> = 53; <AB03> = 54; <AB04> = 55; <AB05> = 56;
    <AB06> = 57; <AB07> = 58; <AB09> = 60; <AB10> = 61;
    <SPCE> = 65;
    <FK02> = 68; <FK03> = 69; <FK10> = 76;
    <UP> = 111; <LEFT> = 113; <RGHT> = 114; <DOWN> = 116;
};
xkb_types "minimal" {
    virtual_modifiers NumLock;
    type "ONE_LEVEL" {
        modifiers = none;
        level_name[Level1] = "Any";
    };
    type "ALPHABETIC" {
        modifiers = Shift;
        map[Shift] = Level2;
        level_name[Level1] = "Base";
        level_name[Level2] = "Caps";
    };
    type "TWO_LEVEL" {
        modifiers = Shift;
        map[Shift] = Level2;
        level_name[Level1] = "Base";
        level_name[Level2] = "Shift";
    };
};
xkb_compatibility "minimal" {
    interpret.useModMapMods = AnyLevel;
    interpret.repeat = False;
    interpret Shift_L {
        action = SetMods(modifiers=Shift);
    };
};
xkb_symbols "us" {
    name[group1] = "English (US)";
    key <ESC>  { [ Escape ] };
    key <AE01> { [ 1, exclam ] };
    key <AE02> { [ 2, at ] };
    key <AE03> { [ 3, numbersign ] };
    key <AE04> { [ 4, dollar ] };
    key <AE05> { [ 5, percent ] };
    key <AE06> { [ 6, asciicircum ] };
    key <AE07> { [ 7, ampersand ] };
    key <AE08> { [ 8, asterisk ] };
    key <AE09> { [ 9, parenleft ] };
    key <AE10> { [ 0, parenright ] };
    key <AE11> { [ minus, underscore ] };
    key <AE12> { [ equal, plus ] };
    key <BKSP> { [ BackSpace ] };
    key <TAB>  { [ Tab, ISO_Left_Tab ] };
    key <AD01> { [ q, Q ] };
    key <AD02> { [ w, W ] };
    key <AD03> { [ e, E ] };
    key <AD04> { [ r, R ] };
    key <AD05> { [ t, T ] };
    key <AD06> { [ y, Y ] };
    key <AD07> { [ u, U ] };
    key <AD08> { [ i, I ] };
    key <AD09> { [ o, O ] };
    key <AD10> { [ p, P ] };
    key <RTRN> { [ Return ] };
    key <AC01> { [ a, A ] };
    key <AC02> { [ s, S ] };
    key <AC03> { [ d, D ] };
    key <AC04> { [ f, F ] };
    key <AC05> { [ g, G ] };
    key <AC06> { [ h, H ] };
    key <AC07> { [ j, J ] };
    key <AC08> { [ k, K ] };
    key <AC09> { [ l, L ] };
    key <LFSH> { [ Shift_L ] };
    key <AB01> { [ z, Z ] };
    key <AB02> { [ x, X ] };
    key <AB03> { [ c, C ] };
    key <AB04> { [ v, V ] };
    key <AB05> { [ b, B ] };
    key <AB06> { [ n, N ] };
    key <AB07> { [ m, M ] };
    key <AB09> { [ period, greater ] };
    key <AB10> { [ slash, question ] };
    key <SPCE> { [ space ] };
    key <FK02> { [ F2 ] };
    key <FK03> { [ F3 ] };
    key <FK10> { [ F10 ] };
    key <UP>   { [ Up ] };
    key <LEFT> { [ Left ] };
    key <RGHT> { [ Right ] };
    key <DOWN> { [ Down ] };
    modifier_map Shift { <LFSH> };
};
};
"""


def _wl_str(s: str) -> bytes:
    raw = s.encode("utf-8") + b"\x00"
    pad = (4 - (len(raw) % 4)) % 4
    return struct.pack("=I", len(raw)) + raw + (b"\x00" * pad)


def _msg(obj_id: int, opcode: int, payload: bytes = b"") -> bytes:
    size = 8 + len(payload)
    return struct.pack("=II", obj_id, (size << 16) | opcode) + payload


class VirtualKeyboard:
    """Persistent zwp_virtual_keyboard_v1 device kept open across test steps."""

    def __init__(self, runtime_dir: str, display: str):
        self._t0 = time.monotonic()
        self._sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self._sock.settimeout(SOCKET_TIMEOUT)
        self._sock.connect(os.path.join(runtime_dir, display))
        self._next_id = 4

        # wl_display(1).get_registry(opcode=1, new_id=2) + sync(opcode=0, new_id=3)
        self._sock.sendall(_msg(1, 1, struct.pack("=I", 2)))
        self._sock.sendall(_msg(1, 0, struct.pack("=I", 3)))

        seat_name = None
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
                    if iface == "wl_seat" and seat_name is None:
                        seat_name = name
                    elif iface == "zwp_virtual_keyboard_manager_v1":
                        mgr_name = name
                elif obj == 3 and op == 0:
                    done = True

        if seat_name is None or mgr_name is None:
            self.close()
            raise RuntimeError(
                f"compositor missing globals: wl_seat={seat_name}, "
                f"zwp_virtual_keyboard_manager_v1={mgr_name}"
            )

        self._seat_id = self._alloc_id()
        self._mgr_id = self._alloc_id()
        self._kbd_id = self._alloc_id()

        # wl_registry(2).bind(seat_name, "wl_seat", 1, seat_id)
        self._sock.sendall(
            _msg(
                2,
                0,
                struct.pack("=I", seat_name)
                + _wl_str("wl_seat")
                + struct.pack("=II", 1, self._seat_id),
            )
        )
        # wl_registry(2).bind(mgr_name, "zwp_virtual_keyboard_manager_v1", 1, mgr_id)
        self._sock.sendall(
            _msg(
                2,
                0,
                struct.pack("=I", mgr_name)
                + _wl_str("zwp_virtual_keyboard_manager_v1")
                + struct.pack("=II", 1, self._mgr_id),
            )
        )
        # zwp_virtual_keyboard_manager_v1.create_virtual_keyboard(opcode=0, seat, new_id)
        self._sock.sendall(_msg(self._mgr_id, 0, struct.pack("=II", self._seat_id, self._kbd_id)))

        # Upload XKB v1 keymap via memfd + SCM_RIGHTS.
        keymap_bytes = _XKB_KEYMAP.encode("utf-8") + b"\x00"
        fd = os.memfd_create("swg-e2e-keymap")
        try:
            os.write(fd, keymap_bytes)
            os.lseek(fd, 0, os.SEEK_SET)
            # zwp_virtual_keyboard_v1.keymap(opcode=0, format=1, size) + fd ancillary
            payload = _msg(self._kbd_id, 0, struct.pack("=II", 1, len(keymap_bytes)))
            self._sock.sendmsg(
                [payload],
                [(socket.SOL_SOCKET, socket.SCM_RIGHTS, struct.pack("=i", fd))],
            )
        finally:
            os.close(fd)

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
        as a successfully delivered input event.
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
                    f"virtual keyboard: no wl_display.sync reply within {SOCKET_TIMEOUT}s"
                )
            try:
                self._sock.settimeout(remaining)
                chunk = self._sock.recv(4096)
            except TimeoutError as exc:
                raise RuntimeError(
                    f"virtual keyboard: no wl_display.sync reply within {SOCKET_TIMEOUT}s"
                ) from exc
            finally:
                self._sock.settimeout(SOCKET_TIMEOUT)
            if not chunk:
                raise RuntimeError(
                    "virtual keyboard: compositor closed the Wayland socket before "
                    "acknowledging the input event"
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

    def _send_key(self, code: int, state: int) -> None:
        # zwp_virtual_keyboard_v1.key(opcode=1, time, key, state)
        self._sock.sendall(_msg(self._kbd_id, 1, struct.pack("=III", self._now_ms(), code, state)))

    def _send_modifiers(self, depressed: int) -> None:
        # zwp_virtual_keyboard_v1.modifiers(opcode=2, depressed, latched, locked, group)
        self._sock.sendall(_msg(self._kbd_id, 2, struct.pack("=IIII", depressed, 0, 0, 0)))

    def tap_key(self, name: str) -> None:
        code = NAMED_KEYS[name]
        self._send_key(code, 1)
        self._send_key(code, 0)
        self._roundtrip()

    def type_text(self, text: str) -> None:
        for ch in text:
            code, shifted = CHAR_MAP[ch]
            if shifted:
                self._send_key(KEY_LEFTSHIFT, 1)
                self._send_modifiers(SHIFT_MASK)
            self._send_key(code, 1)
            self._send_key(code, 0)
            if shifted:
                self._send_key(KEY_LEFTSHIFT, 0)
                self._send_modifiers(0)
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
