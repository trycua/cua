# SPDX-License-Identifier: MIT
# The helper's input gate, driven by a raw libei client like the driver's.
# Windows A and B log every key and click they receive to argv[1].
import ctypes as C
import dbus
import json
import os
import sys
import threading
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


print("version", int(helper.GetVersion()))
drv = Client("cua-driver 4242")
other = Client("other-tool")
print(
    "devices", ei.ei_device_get_name(drv.kbd).decode(), "|", ei.ei_device_get_name(drv.ptr).decode()
)
results = []


def check(name, ok, detail):
    results.append(ok)
    print(("PASS" if ok else "FAIL"), name, detail)


activate("A")
fresh()
a = arm("A")
drv.tap(30)
st = disarm(a)
got = log()
check(
    "1 target focused: key reaches A",
    got == ["A key a"] and st == {"passed": 1, "dropped": 0},
    (got, st),
)
activate("B")
fresh()
a = arm("A")
drv.tap(48)
st = disarm(a)
got = log()
check(
    "2 other window focused: key dropped, B gets nothing",
    got == [] and st["dropped"] == 1 and st["passed"] == 0,
    (got, st),
)
fresh()
drv.tap(46)
got = log()
check("3 no gate armed: key goes to focused B as before", got == ["B key c"], got)
check("4 non-cua client cannot be gated", "error" in arm("A", "other-tool"), "")
activate("B")
fresh()
a = arm("A")
other.tap(32)
st = disarm(a)
got = log()
check(
    "5 armed gate leaves other clients alone",
    got == ["B key d"] and st == {"passed": 0, "dropped": 0},
    (got, st),
)
activate("A")
fresh()
a = arm("A")
drv.key(32, True)
activate("B")
drv.key(32, False)
drv.tap(18)
st = disarm(a)
got = log()
check(
    "6 focus moves mid-input: rest dropped, nothing reaches B",
    got == ["A key d"] and st == {"passed": 1, "dropped": 1},
    (got, st),
)
activate("B")
fresh()
a = arm("A")
drv.click(*centre("B"))
st = disarm(a)
got = log()
check(
    "7 click aimed at B while armed for A: dropped",
    got == [] and st["passed"] == 0 and st["dropped"] >= 1,
    (got, st),
)
activate("A")
fresh()
a = arm("A")
drv.click(*centre("A"))
st = disarm(a)
got = log()
check(
    "8 click on A while armed for A: reaches A",
    got == ["A click 1"] and st["dropped"] == 0,
    (got, st),
)
check("9 client with no libei device cannot be armed", "error" in arm("A", "cua-driver 9999"), "")
priv = dbus.bus.BusConnection(os.environ["DBUS_SESSION_BUS_ADDRESS"])
ph = dbus.Interface(
    priv.get_object("org.cua.KWinTarget", "/org/cua/KWinTarget"), "org.cua.KWinTarget"
)
activate("B")
pa = json.loads(str(ph.ArmInput(win("A")["uuid"], "cua-driver 4242")))
priv.close()
time.sleep(0.5)
fresh()
drv.tap(19)
got = log()
again = arm("A")
disarm(again)
check(
    "10 caller connection closes: gate released",
    "arm" in pa and got == ["B key r"] and "arm" in again,
    (pa, got, again),
)
check("11 GetFocus reports the keyboard on Xwayland window X", activate("X", False), "")
fresh()
a = arm("X")
drv.tap(45)
st = disarm(a)
got = log()
check(
    "12 Xwayland target focused: key reaches X",
    got == ["X key x"] and st == {"passed": 1, "dropped": 0},
    (got, st),
)
activate("A")
fresh()
a = arm("X")
drv.tap(45)
st = disarm(a)
got = log()
check(
    "13 armed for Xwayland X, A focused: key dropped",
    got == [] and st == {"passed": 0, "dropped": 1},
    (got, st),
)
activate("X")
fresh()
a = arm("X")
drv.click(*centre("X"))
st = disarm(a)
got = log()
check(
    "14 click on Xwayland X while armed for X: reaches X",
    got == ["X click 1"] and st["dropped"] == 0,
    (got, st),
)

# delta-1 cases (ours, c3b barrier-before-disarm): CloseInput while armed is
# the barrier — nothing the gated client has queued or sends afterwards may
# reach any window; the close returns the arm's final counts; the latch ends
# only with the closer's connection.
activate("A")
fresh()
a = arm("A")
drv.tap(30)  # passes before the close
priv2 = dbus.bus.BusConnection(os.environ["DBUS_SESSION_BUS_ADDRESS"])
closer2 = dbus.Interface(
    priv2.get_object("org.cua.KWinTarget", "/org/cua/KWinTarget"),
    "org.cua.KWinTarget",
)
closed = json.loads(str(closer2.CloseInput()))
time.sleep(0.5)
drv.tap(30)  # sent AFTER the close: the latch must hold it back
got = log()
check(
    "15 close while armed: barrier holds post-close input, counts reported",
    closed.get("closed") is True
    and closed.get("passed", 0) >= 1  # press-count semantics: a tap counts 1 passed (releases pass silently)
    and "drained" in closed
    and got == ["A key a"],
    (closed, got),
)
priv2.close()
time.sleep(0.5)
fresh()
drv.tap(30)  # latch released with the closer: ungated, focused A gets it
got = log()
check(
    "16 close latch ends with the closer's connection: ungated again",
    got == ["A key a"],
    (got,),
)

activate("A")
fresh()
arm("A")
codes = list(range(30, 39))  # 9 taps (evdev QWERTY: a s d f g h j k l), ~120 ms apart
sent = []
stop = threading.Event()


def send_burst():
    for c in codes:
        if stop.is_set():
            return
        drv.tap(c)
        sent.append(c)
        time.sleep(0.07)


t = threading.Thread(target=send_burst)
t.start()
time.sleep(0.3)  # close mid-stream
priv3 = dbus.bus.BusConnection(os.environ["DBUS_SESSION_BUS_ADDRESS"])
closer3 = dbus.Interface(
    priv3.get_object("org.cua.KWinTarget", "/org/cua/KWinTarget"),
    "org.cua.KWinTarget",
)
closed = json.loads(str(closer3.CloseInput()))
t.join()
stop.set()
time.sleep(0.5)
got = log()
landed = [g.split()[-1] for g in got]
codes_ch = {30: "a", 31: "s", 32: "d", 33: "f", 34: "g", 35: "h", 36: "j", 37: "k", 38: "l"}
expected_prefix = [codes_ch[c] for c in sent[: len(landed)]]
k = len(landed)
check(
    "17 close mid-delivery: landed keys are an ordered prefix, tail held back",
    closed.get("closed") is True
    and closed.get("drained") is True
    and 0 < k < len(sent)
    and landed == expected_prefix
    and closed.get("dropped", 0) >= len(sent) - k,  # press-count semantics: held-back presses
    (closed, landed, sent),
)
priv3.close()
time.sleep(0.3)

# delta-1.1 case (ours): the arm owner disconnects mid-closing. The close
# owns the drain through the owner's death — counts + an honest owner_left
# marker in the reply — and the close latch holds the gated client's
# post-death events back until the closer's own connection ends.
activate("A")
fresh()
priv4 = dbus.bus.BusConnection(os.environ["DBUS_SESSION_BUS_ADDRESS"])
owner4 = dbus.Interface(
    priv4.get_object("org.cua.KWinTarget", "/org/cua/KWinTarget"),
    "org.cua.KWinTarget",
)
json.loads(str(owner4.ArmInput(win("A")["uuid"], "cua-driver 4242")))
codes18 = list(range(30, 36))  # 6 taps, ~120 ms apart
sent18 = []


def send_burst18():
    for c in codes18:
        drv.tap(c)
        sent18.append(c)
        time.sleep(0.07)


t18 = threading.Thread(target=send_burst18)
t18.start()
time.sleep(0.25)  # close mid-stream
priv5 = dbus.bus.BusConnection(os.environ["DBUS_SESSION_BUS_ADDRESS"])
closer5 = dbus.Interface(
    priv5.get_object("org.cua.KWinTarget", "/org/cua/KWinTarget"),
    "org.cua.KWinTarget",
)
# The owner must die WHILE CloseInput's drain owns the arm — the call
# blocks on the server, so close the owner's connection from a timer.
t_owner = threading.Timer(0.15, priv4.close)
t_owner.start()
closed18 = json.loads(str(closer5.CloseInput()))
t_owner.join()
t18.join()
time.sleep(0.5)
got = log()
landed = [g.split()[-1] for g in got]
drv.tap(30)  # the client outlives its arm's owner: the latch must hold it
time.sleep(0.4)
held = log()
priv5.close()  # the closer leaves: the latch ends
time.sleep(0.4)
fresh()
drv.tap(30)
released = log()
check(
    "18 owner dies mid-closing: close owns the drain, latch holds until the closer leaves",
    closed18.get("closed") is True
    and closed18.get("owner_left") is True
    and closed18.get("drained") is True
    and 0 < len(landed) < len(sent18)
    and held == got  # raw lines vs raw lines (landed is the char extract)
    and released == ["A key a"],
    (closed18, landed, sent18, held, released),
)

# delta-1.3 case (ours): an arm that has seen NO events closes promptly —
# one quiet window, not the 15 s cap — with drained=true honestly earned,
# zero counts, and the latch holding post-close input until the closer ends.
activate("A")
fresh()
a19 = arm("A")
priv6 = dbus.bus.BusConnection(os.environ["DBUS_SESSION_BUS_ADDRESS"])
closer6 = dbus.Interface(
    priv6.get_object("org.cua.KWinTarget", "/org/cua/KWinTarget"),
    "org.cua.KWinTarget",
)
t0 = time.monotonic()
closed19 = json.loads(str(closer6.CloseInput()))
dur19 = time.monotonic() - t0
time.sleep(0.4)
drv.tap(30)  # post-close: the latch must hold it
time.sleep(0.4)
held19 = log()
priv6.close()
time.sleep(0.4)
fresh()
drv.tap(30)
released19 = log()
check(
    "19 idle arm closes after one quiet window, not the cap",
    closed19.get("closed") is True
    and closed19.get("drained") is True
    and closed19.get("passed", -1) == 0
    and closed19.get("dropped", -1) == 0
    and dur19 < 5.0  # one quiet window (~360 ms floor), far under the 15 s cap
    and held19 == []
    and released19 == ["A key a"],
    (closed19, round(dur19, 3), held19, released19),
)
print("gate suite", sum(results), "/", len(results))
if not all(results):
    sys.exit(1)
