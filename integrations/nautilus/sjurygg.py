# sjurygg file-manager extension for Nautilus (API 4.x), Nemo and Caja (REQ-FMI-001 ... REQ-FMI-011).
#
# The extension calls the D-Bus API of sjuryggd: ListDevices, Cast and the signal DevicesChanged (REQ-FMI-040,
# ARCHITECTURE.md §4.1 and §6). It also starts one program for the dialog of mockup 3 (REQ-CST-021):
# `sjurygg-gtk --ask-queue`, or `sjurygg-qt --ask-queue` on KDE Plasma (REQ-UI-012). It imports only `gi` and the
# standard library. It opens no network connection.

import gettext
import os
import sys

import gi
from gi.repository import Gio, GLib, GObject

# The API versions of each host, newest first. Nautilus 50 installs only the typelib Nautilus-4.1.
VERSIONS = {"Nautilus": ("4.1", "4.0"), "Nemo": ("3.0",), "Caja": ("2.0",)}


def _host():
    """The extension API of the file manager that loads this file. The program name selects it."""
    name = (GLib.get_prgname() or "").lower()
    host = "Nemo" if "nemo" in name else "Caja" if "caja" in name else "Nautilus"
    for version in VERSIONS[host]:
        try:
            gi.require_version(host, version)
            break
        except ValueError:
            # Not installed, or the host loader already set another version. The import below then decides.
            continue
    if host == "Nemo":
        from gi.repository import Nemo as api
    elif host == "Caja":
        from gi.repository import Caja as api
    else:
        from gi.repository import Nautilus as api
    return api


FM = _host()

BUS_NAME = "io.github.wireless_cable.Sjurygg"
PATH = "/io/github/wireless_cable/Sjurygg"
INTERFACE = "io.github.wireless_cable.Sjurygg.Daemon1"
ASK_USER = "io.github.wireless_cable.Sjurygg.Error.AskUser"


def _ask_program(desktop=None):
    """The program that shows the dialog of mockup 3, from PATH (REQ-UI-012): `sjurygg-qt` when XDG_CURRENT_DESKTOP
    has KDE and PATH has sjurygg-qt, else `sjurygg-gtk`."""
    if desktop is None:
        desktop = os.environ.get("XDG_CURRENT_DESKTOP", "")
    kde = any(d.lower() == "kde" for d in desktop.split(":"))
    return "sjurygg-qt" if kde and GLib.find_program_in_path("sjurygg-qt") else "sjurygg-gtk"


ASK_PROGRAM = _ask_program()
# Time limit in ms for ListDevices. The menu waits for it.
LIST_TIMEOUT = 1000


def _locale_dir():
    """The .mo files of the ~/.local install (install.sh): <data>/locale, two folders above
    <data>/nautilus-python/extensions. Else None: the standard folder of the system."""
    here = os.path.dirname(os.path.abspath(__file__))
    d = os.path.normpath(os.path.join(here, "..", "..", "locale"))
    try:
        langs = os.listdir(d)
    except OSError:
        return None
    return d if any(os.path.isfile(os.path.join(d, l, "LC_MESSAGES", "sjurygg.mo")) for l in langs) else None


gettext.bindtextdomain("sjurygg", _locale_dir())


def _(text):
    return gettext.dgettext("sjurygg", text)


PROTOCOLS = {"cast": "Google Cast", "fcast": "FCast"}
MEDIA = ("video/", "audio/", "image/")
# Longest address in a label, in characters. Each IPv6 address fits; only a long host name is cut.
LABEL_ADDRESS_CHARS = 40


def mnemonic_safe(text):
    """Menu labels use `_` for a mnemonic. A device name shows its `_` as it is."""
    return text.replace("_", "__")


def is_manual(device_id):
    """A device that the user added. The daemon gives only these the prefix `manual:`."""
    return device_id.startswith("manual:")


def device_label(device_id, name, protocol, addresses, playing):
    """`name — protocol · address · playing` (REQ-FMI-003), as `DeviceRow::label_detail` in sjurygg-dbus. `name` comes
    from the network: the daemon cleaned it (B3). Any host on the network can announce the name of an added device,
    so only an added device shows its address."""
    parts = [PROTOCOLS.get(protocol, "")]
    if is_manual(device_id) and addresses:
        address = addresses[0]
        if len(address) > LABEL_ADDRESS_CHARS:
            address = address[:LABEL_ADDRESS_CHARS - 1] + "…"
        parts.append(address)
    if playing:
        parts.append(_("playing"))
    detail = " · ".join(p for p in parts if p)
    label = name + " — " + detail if detail else name
    return mnemonic_safe(label)


def castable(info):
    """A local file of a media type, or a local folder (REQ-FMI-002). The daemon skips the other files."""
    if info.get_uri_scheme() != "file":
        return False
    if info.is_directory():
        return True
    return (info.get_mime_type() or "").startswith(MEDIA)


class SjuryggMenu(GObject.GObject, FM.MenuProvider):
    def __init__(self):
        super().__init__()
        self.proxy = None
        try:
            self.proxy = Gio.DBusProxy.new_for_bus_sync(
                Gio.BusType.SESSION,
                Gio.DBusProxyFlags.DO_NOT_LOAD_PROPERTIES,
                None,
                BUS_NAME,
                PATH,
                INTERFACE,
                None,
            )
            self.proxy.connect("g-signal", self.on_signal)
        except GLib.Error as e:
            print("sjurygg: no session bus:", e.message, file=sys.stderr)

    def on_signal(self, _proxy, _sender, signal, _params):
        # REQ-FMI-010: the next context menu shows the new device list.
        if signal == "DevicesChanged":
            self.emit_items_updated_signal()

    def devices(self):
        """Rows of ListDevices: (id, name, protocol, addresses, playing). The devices that the user added come first.
        Each group is sorted by name (case-insensitive), then ID. Empty when the daemon does not answer in
        LIST_TIMEOUT."""
        if self.proxy is None:
            return []
        try:
            reply = self.proxy.call_sync("ListDevices", None, Gio.DBusCallFlags.NONE, LIST_TIMEOUT, None)
        except GLib.Error as e:
            print("sjurygg: ListDevices failed:", e.message, file=sys.stderr)
            return []
        return sorted(reply.unpack()[0], key=lambda r: (not is_manual(r[0]), r[1].lower(), r[0]))

    def get_file_items(self, *args):
        # Nautilus 4 gives (files). Nemo and Caja give (window, files).
        files = args[-1]
        if not any(castable(f) for f in files):
            return []
        uris = [f.get_uri() for f in files if f.get_uri_scheme() == "file"]
        top = FM.MenuItem(name="Sjurygg::Cast", label=_("Cast to Device"))
        sub = FM.Menu()
        top.set_submenu(sub)
        rows = self.devices()
        for n, row in enumerate(rows):
            if n and is_manual(rows[n - 1][0]) and not is_manual(row[0]):
                # The menu API has no separator: a row that the user cannot select divides the two groups, as
                # `menu_groups` in sjurygg-dbus.
                sub.append_item(FM.MenuItem(name="Sjurygg::Found", label=_("Found on this network"), sensitive=False))
            item = FM.MenuItem(name="Sjurygg::Device%d" % n, label=device_label(*row))
            item.connect("activate", self.on_cast, uris, row[0])
            sub.append_item(item)
        if not rows:
            # ponytail: the daemon does not report a running search. With no device, the row says "Searching…".
            # Show it during a real search when ListDevices reports one.
            sub.append_item(FM.MenuItem(name="Sjurygg::Searching", label=_("Searching…"), sensitive=False))
        return [top]

    def get_background_items(self, *args):
        return []

    def on_cast(self, _item, uris, device_id, mode="ask"):
        self.proxy.call(
            "Cast",
            GLib.Variant("(asss)", (uris, device_id, mode)),
            Gio.DBusCallFlags.NONE,
            -1,
            None,
            self.on_cast_done,
            (uris, device_id, mode),
        )

    def on_cast_done(self, proxy, result, call):
        uris, device_id, mode = call
        try:
            proxy.call_finish(result)
        except GLib.Error as e:
            if mode == "ask" and Gio.DBusError.get_remote_error(e) == ASK_USER:
                self.ask_queue(uris, device_id)
            else:
                print("sjurygg: Cast failed:", e.message, file=sys.stderr)

    def ask_queue(self, uris, device_id):
        """The device plays a queue: the dialog of mockup 3 asks and casts (REQ-CST-021). The device ID is one
        argument after `--device`, the URIs come after `--`: no shell reads them."""
        argv = [ASK_PROGRAM, "--ask-queue", "--device", device_id, "--"] + uris
        try:
            Gio.Subprocess.new(argv, Gio.SubprocessFlags.NONE)
        except GLib.Error as e:
            # Without the dialog, add the files at the end of the queue: the user loses nothing that plays.
            print("sjurygg: cannot start", ASK_PROGRAM + ":", e.message, file=sys.stderr)
            self.on_cast(None, uris, device_id, "append")
