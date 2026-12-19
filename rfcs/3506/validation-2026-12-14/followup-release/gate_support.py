# SPDX-License-Identifier: MIT
# The helper's input gate, driven by a raw libei client like the driver's.
# Windows A and B log every key and click they receive to argv[1].
import ctypes as C
import dbus
import json
import os
import sys
import time
import tempfile

LOG = sys.argv[1]
bus = dbus.SessionBus()
helper = dbus.Interface(
    bus.get_object("org.cua.KWinTarget", "/org/cua/KWinTarget"), "org.cua.KWinTarget"
)


def windows():
    return json.loads(str(helper.GetWindows()))


def win(title):
    return next(w for w in windows() if w["title"] == title)


def activate(title, must_focus=True):
    js = tempfile.NamedTemporaryFile("w", suffix=".js", delete=False)
    js.write(
        "for (const w of workspace.windowList()) if (w.caption === %s) workspace.activeWindow = w;"
        % json.dumps(title)
    )
    js.close()
    s = dbus.Interface(bus.get_object("org.kde.KWin", "/Scripting"), "org.kde.kwin.Scripting")
    sid = s.loadScript(js.name, "cuatest-activate", signature="ss")
    dbus.Interface(
        bus.get_object("org.kde.KWin", f"/Scripting/Script{sid}"), "org.kde.kwin.Script"
    ).run()
    time.sleep(0.3)
    s.unloadScript("cuatest-activate")
    for _ in range(40):
        if json.loads(str(helper.GetFocus(win(title)["uuid"])))["keyboard"]:
            return True
        time.sleep(0.05)
    if must_focus:
        raise SystemExit(f"could not focus {title}")
    return False


ei = C.CDLL("libei.so.1")
for f, r, a in [
    ("ei_new_sender", C.c_void_p, [C.c_void_p]),
    ("ei_configure_name", None, [C.c_void_p, C.c_char_p]),
    ("ei_setup_backend_fd", C.c_int, [C.c_void_p, C.c_int]),
    ("ei_dispatch", None, [C.c_void_p]),
    ("ei_get_event", C.c_void_p, [C.c_void_p]),
    ("ei_event_get_type", C.c_int, [C.c_void_p]),
    ("ei_event_get_seat", C.c_void_p, [C.c_void_p]),
    ("ei_event_get_device", C.c_void_p, [C.c_void_p]),
    ("ei_event_unref", C.c_void_p, [C.c_void_p]),
    ("ei_device_ref", C.c_void_p, [C.c_void_p]),
    ("ei_device_has_capability", C.c_bool, [C.c_void_p, C.c_int]),
    ("ei_device_get_name", C.c_char_p, [C.c_void_p]),
    ("ei_device_start_emulating", None, [C.c_void_p, C.c_uint32]),
    ("ei_device_frame", None, [C.c_void_p, C.c_uint64]),
    ("ei_now", C.c_uint64, [C.c_void_p]),
    ("ei_device_keyboard_key", None, [C.c_void_p, C.c_uint32, C.c_bool]),
    ("ei_device_pointer_motion_absolute", None, [C.c_void_p, C.c_double, C.c_double]),
    ("ei_device_button_button", None, [C.c_void_p, C.c_uint32, C.c_bool]),
]:
    getattr(ei, f).restype = r
    getattr(ei, f).argtypes = a
KBD, ABS, BTN = 1 << 2, 1 << 1, 1 << 5


class Client:
    def __init__(self, name):
        eis = dbus.Interface(
            bus.get_object("org.kde.KWin", "/org/kde/KWin/EIS/RemoteDesktop"),
            "org.kde.KWin.EIS.RemoteDesktop",
        )
        fd, _cookie = eis.connectToEIS(3)
        self.ei = ei.ei_new_sender(None)
        ei.ei_configure_name(self.ei, name.encode())
        assert ei.ei_setup_backend_fd(self.ei, fd.take()) == 0
        self.kbd = self.ptr = None
        self.seq = 1
        for _ in range(100):
            self.pump()
            if self.kbd and self.ptr:
                return
            time.sleep(0.05)
        raise SystemExit("no libei devices")

    def pump(self):
        ei.ei_dispatch(self.ei)
        while ev := ei.ei_get_event(self.ei):
            t = ei.ei_event_get_type(ev)
            if t == 3:
                ei.ei_seat_bind_capabilities(
                    C.c_void_p(ei.ei_event_get_seat(ev)),
                    C.c_int(KBD),
                    C.c_int(ABS),
                    C.c_int(BTN),
                    C.c_int(1 << 0),
                    C.c_int(1 << 4),
                    C.c_void_p(None),
                )
            elif t == 8:
                d = ei.ei_event_get_device(ev)
                if ei.ei_device_has_capability(d, KBD):
                    self.kbd = ei.ei_device_ref(d)
                elif ei.ei_device_has_capability(d, ABS):
                    self.ptr = ei.ei_device_ref(d)
                ei.ei_device_start_emulating(ei.ei_device_ref(d), self.seq)
                self.seq += 1
            ei.ei_event_unref(ev)

    def key(self, code, press):
        ei.ei_device_keyboard_key(self.kbd, code, press)
        ei.ei_device_frame(self.kbd, ei.ei_now(self.ei))
        self.pump()
        time.sleep(0.05)

    def tap(self, code):
        self.key(code, True)
        self.key(code, False)

    def click(self, x, y):
        ei.ei_device_pointer_motion_absolute(self.ptr, x, y)
        ei.ei_device_frame(self.ptr, ei.ei_now(self.ei))
        self.pump()
        time.sleep(0.05)
        for p in (True, False):
            ei.ei_device_button_button(self.ptr, 0x110, p)
            ei.ei_device_frame(self.ptr, ei.ei_now(self.ei))
            self.pump()
            time.sleep(0.05)


def log():
    time.sleep(0.4)
    return open(LOG).read().split("\n")[:-1]


def fresh():
    open(LOG, "w").close()


def arm(title, client="cua-driver 4242"):
    return json.loads(str(helper.ArmInput(win(title)["uuid"], client)))


def disarm(a):
    return json.loads(str(helper.DisarmInput(dbus.UInt64(a["arm"]))))


def centre(title):
    w = win(title)
    return w["x"] + w["w"] / 2, w["y"] + w["h"] / 2
