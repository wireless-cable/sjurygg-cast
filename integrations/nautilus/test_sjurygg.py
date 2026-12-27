"""Tests of sjurygg.py without a file manager (REQ-FMI-002, 003, 010, 011, 040, REQ-CST-021).

Run on a private session bus:

    dbus-run-session --config-file=tests/a11y/session.conf -- python3 -I integrations/nautilus/test_sjurygg.py

A fake sjuryggd (this file with `--fake-daemon`) serves Daemon1 in a child process. Fake `Nautilus` and `Nemo`
modules stand in for the extension APIs.
"""

import ast
import importlib.util
import os
import subprocess
import sys
import tempfile
import time
import types
import unittest

from gi.repository import Gio, GLib

# No __pycache__ next to the extension in the source tree.
sys.dont_write_bytecode = True

HERE = os.path.dirname(os.path.abspath(__file__))
EXTENSION = os.path.join(HERE, "sjurygg.py")
BUS_NAME = "io.github.wireless_cable.Sjurygg"
PATH = "/io/github/wireless_cable/Sjurygg"
INTERFACE = "io.github.wireless_cable.Sjurygg.Daemon1"
FAKE = "test.sjurygg.Fake"

XML = """
<node>
  <interface name="io.github.wireless_cable.Sjurygg.Daemon1">
    <method name="ListDevices"><arg type="a(sssasb)" direction="out"/></method>
    <method name="Cast">
      <arg type="as" direction="in"/><arg type="s" direction="in"/><arg type="s" direction="in"/>
      <arg type="o" direction="out"/>
    </method>
    <signal name="DevicesChanged"/>
  </interface>
  <interface name="test.sjurygg.Fake">
    <method name="Calls"><arg type="a(asss)" direction="out"/></method>
    <method name="SetDevices"><arg type="a(sssasb)" direction="in"/></method>
    <method name="Emit"/>
    <method name="SetDelay"><arg type="u" direction="in"/></method>
  </interface>
</node>
"""

HOSTILE = "My_TV‮ [x]=;%u $(id) `id` \"q\""
DEVICES = [
    ("cast:1", HOSTILE, "cast", ["172.20.0.2"], True),
    ("fcast:Desk", "Desk", "fcast", ["172.20.0.3"], False),
    ("manual:busy", "Busy", "unknown", [], True),
]


def fake_daemon():
    """Serves Daemon1. Records each Cast. `manual:busy` answers AskUser to the mode `ask`."""
    state = {"devices": list(DEVICES), "calls": [], "delay": 0}
    node = Gio.DBusNodeInfo.new_for_xml(XML)
    loop = GLib.MainLoop()

    def call(conn, _sender, _path, iface, method, params, inv):
        if method == "ListDevices":
            answer = GLib.Variant("(a(sssasb))", (state["devices"],))
            if state["delay"]:
                GLib.timeout_add(state["delay"], lambda: inv.return_value(answer))
            else:
                inv.return_value(answer)
        elif method == "SetDelay":
            state["delay"] = params.unpack()[0]
            inv.return_value(None)
        elif method == "Cast":
            uris, device, mode = params.unpack()
            state["calls"].append((uris, device, mode))
            if device == "manual:busy" and mode == "ask":
                inv.return_dbus_error(BUS_NAME + ".Error.AskUser", "")
            else:
                inv.return_value(GLib.Variant("(o)", (PATH + "/session/1",)))
        elif method == "Calls":
            inv.return_value(GLib.Variant("(a(asss))", (state["calls"],)))
        elif method == "SetDevices":
            state["devices"] = params.unpack()[0]
            inv.return_value(None)
        elif method == "Emit":
            conn.emit_signal(None, PATH, INTERFACE, "DevicesChanged", None)
            inv.return_value(None)

    def acquired(conn, _name):
        for i in node.interfaces:
            conn.register_object(PATH, i, call, None, None)

    Gio.bus_own_name(Gio.BusType.SESSION, BUS_NAME, Gio.BusNameOwnerFlags.NONE, acquired, None, None)
    loop.run()


def spin_until(check, seconds=5.0):
    end = time.monotonic() + seconds
    ctx = GLib.MainContext.default()
    while time.monotonic() < end:
        while ctx.pending():
            ctx.iteration(False)
        if check():
            return True
        time.sleep(0.01)
    return False


def fake_api(name):
    """A module with MenuProvider, MenuItem and Menu like the Nautilus 4 and Nemo 3 APIs."""
    api = types.ModuleType("gi.repository." + name)

    class MenuProvider:
        updates = 0

        def emit_items_updated_signal(self):
            MenuProvider.updates += 1

    class MenuItem:
        def __init__(self, name, label, sensitive=True, **_kw):
            self.name, self.label, self.sensitive = name, label, sensitive
            self.submenu, self.handlers = None, []

        def set_submenu(self, menu):
            self.submenu = menu

        def connect(self, signal, cb, *args):
            self.handlers.append((signal, cb, args))

        def activate(self):
            for signal, cb, args in self.handlers:
                if signal == "activate":
                    cb(self, *args)

    class Menu:
        def __init__(self):
            self.items = []

        def append_item(self, item):
            self.items.append(item)

        def get_items(self):
            return self.items

    api.MenuProvider, api.MenuItem, api.Menu = MenuProvider, MenuItem, Menu
    return api


class FakeFile:
    def __init__(self, uri, mime, folder=False):
        self.uri, self.mime, self.folder = uri, mime, folder

    def get_uri(self):
        return self.uri

    def get_uri_scheme(self):
        return self.uri.split(":", 1)[0]

    def get_mime_type(self):
        return self.mime

    def is_directory(self):
        return self.folder


def load_extension(host, prgname):
    GLib.set_prgname(prgname)
    sys.modules["gi.repository." + host] = fake_api(host)
    spec = importlib.util.spec_from_file_location("sjurygg_" + host, EXTENSION)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def fake_call(method, args=None, sig=None):
    bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
    v = bus.call_sync(BUS_NAME, PATH, FAKE, method, args, sig and GLib.VariantType(sig), 0, 2000, None)
    return v.unpack()[0] if sig else None


MKV = FakeFile("file:///m/ep%2001.mkv", "video/x-matroska")
TXT = FakeFile("file:///m/notes.txt", "text/plain")
FOLDER = FakeFile("file:///m/Holiday", "inode/directory", folder=True)
REMOTE = FakeFile("sftp://host/m/a.mkv", "video/x-matroska")


class ExtensionTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.child = subprocess.Popen([sys.executable, "-I", os.path.abspath(__file__), "--fake-daemon"])
        bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)

        def owned():
            v = bus.call_sync("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus",
                              "NameHasOwner", GLib.Variant("(s)", (BUS_NAME,)), None, 0, 1000, None)
            return v.unpack()[0]

        assert spin_until(owned), "the fake daemon did not start"
        cls.ext = load_extension("Nautilus", "org.gnome.Nautilus")

    @classmethod
    def tearDownClass(cls):
        cls.child.terminate()
        cls.child.wait()

    def setUp(self):
        fake_call("SetDevices", GLib.Variant("(a(sssasb))", (DEVICES,)))
        self.menu = self.ext.SjuryggMenu()

    def test_fmi_002_only_media_or_folder_shows_the_entry(self):
        self.assertEqual(self.menu.get_file_items([TXT]), [])
        self.assertEqual(self.menu.get_file_items([REMOTE]), [])
        self.assertEqual(len(self.menu.get_file_items([TXT, MKV])), 1)
        self.assertEqual(len(self.menu.get_file_items([FOLDER])), 1)

    def test_fmi_003_device_rows(self):
        (top,) = self.menu.get_file_items([MKV])
        self.assertEqual(top.label, "Cast to Device")
        labels = [i.label for i in top.submenu.get_items()]
        # The added device is first. The name stays as the daemon sent it, except `_`, which would be a
        # mnemonic.
        self.assertEqual(labels[:3], ["Busy — playing", "Found on this network", "Desk — FCast"])
        self.assertEqual(labels[3], HOSTILE.replace("_", "__") + " — Google Cast · playing")

    def test_fmi_003_added_device_is_first_and_shows_its_address(self):
        host = "tv." + "a" * 60 + ".lan"
        fake_call("SetDevices", GLib.Variant("(a(sssasb))", ([
            ("fcast:Living Room TV", "Living Room TV", "fcast", ["172.20.0.66"], False),
            ("cast:0", "! first", "cast", ["172.20.0.5"], False),
            ("manual:z", "z_z", "unknown", [host, "172.20.0.9"], False),
            ("manual:172.20.0.7:46899", "Living Room TV", "fcast", ["172.20.0.7", "fe80::1"], True),
            ("manual:none", "No address", "cast", [], False),
        ],)))
        (top,) = self.menu.get_file_items([MKV])
        self.assertEqual([i.label for i in top.submenu.get_items()], [
            "Living Room TV — FCast · 172.20.0.7 · playing",
            "No address — Google Cast",
            "z__z — " + host[:39] + "…",
            "Found on this network",
            "! first — Google Cast",
            "Living Room TV — FCast",
        ])
        # The first row casts to the added device.
        self.assertEqual(self.menu.devices()[0][0], "manual:172.20.0.7:46899")

    def test_fmi_003_row_between_added_and_found_devices(self):
        added = [("manual:%d" % n, "TV", "cast", [], False) for n in range(2)]
        found = [("cast:%d" % n, "TV", "cast", [], False) for n in range(2)]
        for devices, index in ((added + found, 2), (added, None), (found, None)):
            fake_call("SetDevices", GLib.Variant("(a(sssasb))", (devices,)))
            (top,) = self.menu.get_file_items([MKV])
            items = top.submenu.get_items()
            off = [(n, i.label) for n, i in enumerate(items) if not i.sensitive]
            self.assertEqual(off, [] if index is None else [(index, "Found on this network")])
            self.assertEqual([bool(i.handlers) for i in items], [i.sensitive for i in items])
            self.assertEqual(len({i.name for i in items}), len(items))

    def test_fmi_003_no_device_says_searching(self):
        fake_call("SetDevices", GLib.Variant("(a(sssasb))", ([],)))
        (top,) = self.menu.get_file_items([MKV])
        (row,) = top.submenu.get_items()
        self.assertEqual((row.label, row.sensitive), ("Searching…", False))

    def test_fmi_003_daemon_down_says_searching(self):
        self.ext.BUS_NAME = "io.github.wireless_cable.Nobody"
        try:
            menu = self.ext.SjuryggMenu()
        finally:
            self.ext.BUS_NAME = BUS_NAME
        self.assertEqual(menu.devices(), [])
        (top,) = menu.get_file_items([MKV])
        self.assertEqual([i.label for i in top.submenu.get_items()], ["Searching…"])

    def test_fmi_003_slow_daemon_waits_at_most_1_s(self):
        fake_call("SetDelay", GLib.Variant("(u)", (3000,)))
        try:
            t0 = time.monotonic()
            rows = self.menu.devices()
            spent = time.monotonic() - t0
        finally:
            fake_call("SetDelay", GLib.Variant("(u)", (0,)))
        self.assertEqual(rows, [])
        self.assertLess(spent, 2.0)
        self.assertGreaterEqual(spent, 0.9)

    def test_cast_sends_the_file_uris_and_the_device_id(self):
        before = len(fake_call("Calls", None, "(a(asss))"))
        (top,) = self.menu.get_file_items([MKV, TXT, REMOTE, FOLDER])
        top.submenu.get_items()[3].activate()
        self.assertTrue(spin_until(lambda: len(fake_call("Calls", None, "(a(asss))")) > before))
        uris, device, mode = fake_call("Calls", None, "(a(asss))")[-1]
        self.assertEqual((device, mode), ("cast:1", "ask"))
        # The daemon skips the text file. A remote file never goes to the daemon.
        self.assertEqual(uris, [MKV.uri, TXT.uri, FOLDER.uri])

    def cast_to_busy(self):
        """Casts MKV to `manual:busy`, which answers AskUser. Returns the index of the first new Cast call."""
        before = len(fake_call("Calls", None, "(a(asss))"))
        (top,) = self.menu.get_file_items([MKV])
        top.submenu.get_items()[0].activate()
        return before

    def test_cst_021_ask_user_starts_the_dialog(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = os.path.join(tmp, "argv")
            fake = os.path.join(tmp, "sjurygg-gtk")
            with open(fake, "w", encoding="utf-8") as f:
                f.write('#!/bin/sh\nprintf "%s\\n" "$@" > "$0.tmp" && mv "$0.tmp" "' + out + '"\n')
            os.chmod(fake, 0o700)
            self.ext.ASK_PROGRAM = fake
            try:
                before = self.cast_to_busy()
                self.assertTrue(spin_until(lambda: os.path.exists(out)), "the dialog did not start")
            finally:
                self.ext.ASK_PROGRAM = "sjurygg-gtk"
            with open(out, encoding="utf-8") as f:
                argv = f.read().splitlines()
        self.assertEqual(argv, ["--ask-queue", "--device", "manual:busy", "--", MKV.uri])
        # The dialog casts. The extension sends no second Cast.
        modes = [c[2] for c in fake_call("Calls", None, "(a(asss))")[before:]]
        self.assertEqual(modes, ["ask"])

    def test_ui_012_ask_program_of_the_desktop(self):
        with tempfile.TemporaryDirectory() as tmp:
            qt = os.path.join(tmp, "sjurygg-qt")
            with open(qt, "w", encoding="utf-8") as f:
                f.write("#!/bin/sh\n")
            os.chmod(qt, 0o700)
            path = os.environ.get("PATH", "")
            try:
                os.environ["PATH"] = tmp + os.pathsep + path
                self.assertEqual(self.ext._ask_program("KDE"), "sjurygg-qt")
                self.assertEqual(self.ext._ask_program("ubuntu:KDE"), "sjurygg-qt")
                self.assertEqual(self.ext._ask_program("GNOME"), "sjurygg-gtk")
                self.assertEqual(self.ext._ask_program(""), "sjurygg-gtk")
                # Control: without sjurygg-qt in PATH, also KDE gets the GTK dialog.
                os.environ["PATH"] = path
                self.assertEqual(self.ext._ask_program("KDE"), "sjurygg-gtk")
            finally:
                os.environ["PATH"] = path

    def test_cst_021_no_dialog_program_appends(self):
        self.ext.ASK_PROGRAM = "/nonexistent/sjurygg-gtk"
        try:
            before = self.cast_to_busy()
            self.assertTrue(spin_until(lambda: len(fake_call("Calls", None, "(a(asss))")) >= before + 2))
        finally:
            self.ext.ASK_PROGRAM = "sjurygg-gtk"
        modes = [c[2] for c in fake_call("Calls", None, "(a(asss))")[before:]]
        self.assertEqual(modes, ["ask", "append"])

    def test_fmi_010_devices_changed_updates_the_menu(self):
        provider = self.ext.FM.MenuProvider
        before = provider.updates
        fake_call("Emit")
        self.assertTrue(spin_until(lambda: provider.updates > before))

    def test_fmi_011_nemo_uses_the_same_code(self):
        nemo = load_extension("Nemo", "nemo")
        self.assertIs(nemo.FM, sys.modules["gi.repository.Nemo"])
        (top,) = nemo.SjuryggMenu().get_file_items(object(), [MKV])
        self.assertEqual(len(top.submenu.get_items()), 4)

    def test_fmi_040_imports_only_gi_and_the_standard_library(self):
        with open(EXTENSION, encoding="utf-8") as f:
            tree = ast.parse(f.read())
        names = set()
        for node in ast.walk(tree):
            if isinstance(node, ast.Import):
                names |= {a.name.split(".")[0] for a in node.names}
            elif isinstance(node, ast.ImportFrom):
                names.add(node.module.split(".")[0])
        self.assertTrue(names <= {"gi"} | set(sys.stdlib_module_names), names)
        self.assertFalse(names & {"socket", "http", "urllib", "ssl", "asyncio"}, names)


if __name__ == "__main__":
    if sys.argv[1:] == ["--fake-daemon"]:
        fake_daemon()
    else:
        unittest.main()
