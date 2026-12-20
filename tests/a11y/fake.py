# MV-L10N-010 tool. A fake sjuryggd on the session bus: Daemon1 with the settings and device-limit calls,
# ObjectManager and one playing Session1, three devices (one manual), OpenFirewallPort (FAKE_OPEN=false: refused; slowtrue, slowfalse).
# It logs the calls to the file argv[1]. It owns the daemon name, so that D-Bus activation starts no real sjuryggd.
import os, sys
from gi.repository import Gio, GLib
LOG = sys.argv[1]
BUS = "io.github.wireless_cable.Sjurygg"; PATH = "/io/github/wireless_cable/Sjurygg"; SPATH = PATH + "/session/1"
SI = "io.github.wireless_cable.Sjurygg.Session1"
XML = """<node>
<interface name="io.github.wireless_cable.Sjurygg.Daemon1">
 <method name="ListDevices"><arg type="a(sssasb)" direction="out"/></method>
 <method name="Cast"><arg type="as" direction="in"/><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="o" direction="out"/></method>
 <method name="SetSetting"><arg type="s" direction="in"/><arg type="v" direction="in"/></method>
 <method name="GetSettings"><arg type="a{sv}" direction="out"/></method>
 <method name="GetDeviceLimits"><arg type="a{s(ut)}" direction="out"/></method>
 <method name="SetDeviceLimit"><arg type="s" direction="in"/><arg type="u" direction="in"/><arg type="t" direction="in"/></method>
 <method name="AddDevice"><arg type="s" direction="in"/><arg type="s" direction="out"/></method>
 <method name="RemoveDevice"><arg type="s" direction="in"/></method>
 <signal name="DevicesChanged"/>
</interface>
<interface name="org.freedesktop.DBus.ObjectManager">
 <method name="GetManagedObjects"><arg type="a{oa{sa{sv}}}" direction="out"/></method>
 <signal name="InterfacesAdded"><arg type="o"/><arg type="a{sa{sv}}"/></signal>
 <signal name="InterfacesRemoved"><arg type="o"/><arg type="as"/></signal>
</interface></node>"""
SXML = """<node><interface name="io.github.wireless_cable.Sjurygg.Session1">
 <method name="Pause"/><method name="Resume"/><method name="Next"/><method name="Previous"/><method name="Stop"/>
 <method name="Seek"><arg type="d" direction="in"/></method><method name="SetVolume"><arg type="d" direction="in"/></method>
 <method name="SetTextTrack"><arg type="s" direction="in"/></method><method name="SetBurnIn"><arg type="b" direction="in"/></method>
 <method name="OpenFirewallPort"><arg type="b" direction="out"/></method>
 <property name="Device" type="s" access="read"/><property name="State" type="s" access="read"/>
 <property name="Position" type="d" access="read"/><property name="Duration" type="d" access="read"/>
 <property name="Item" type="s" access="read"/><property name="Queue" type="as" access="read"/>
 <property name="TextTracks" type="a(ss)" access="read"/><property name="Transcode" type="b" access="read"/>
 <signal name="Error"><arg type="s"/><arg type="as"/></signal>
</interface></node>"""
PROPS = {"Device": GLib.Variant("s", "cast:1"), "State": GLib.Variant("s", "playing"), "Position": GLib.Variant("d", 754.0),
         "Duration": GLib.Variant("d", 2580.0), "Item": GLib.Variant("s", "ep01.mkv"),
         "Queue": GLib.Variant("as", ["ep01.mkv", "ep02.mkv", "ep03.mkv"]),
         "TextTracks": GLib.Variant("a(ss)", [("3", "English"), ("4", "Deutsch")]), "Transcode": GLib.Variant("b", True)}
SETTINGS = {"already_playing": GLib.Variant("s", "ask"), "image_advance": GLib.Variant("u", 8), "image_transition": GLib.Variant("s", "fade"),
            "port": GLib.Variant("q", 47800), "open_window": GLib.Variant("b", False),
            "gpu": GLib.Variant("s", "auto"), "burn_in": GLib.Variant("b", False)}
LIMITS = {"cast:1": (1080, 0)}
ADDED = []
def log(t):
    with open(LOG, "a") as f: f.write(t + "\n")
def call(conn, _s, _p, iface, method, params, inv):
    if method == "ListDevices":
        inv.return_value(GLib.Variant("(a(sssasb))", ([("cast:1", "Living Room TV", "cast", ["172.20.0.2"], True), ("fcast:2", "Desk", "fcast", [], False), ("manual:172.20.140.7", "Office monitor", "cast", ["172.20.140.7"], False)] + ADDED,)))
    elif method == "Cast":
        u, d, m = params.unpack(); log("cast %s %s" % (d, m))
        if m == "ask": inv.return_dbus_error(BUS + ".Error.AskUser", "")
        else: inv.return_value(GLib.Variant("(o)", (SPATH,)))
    elif method == "SetSetting":
        k, v = params.unpack(); log("set %s %r" % (k, v))
        # 47999 is a refused value in the range of the window: the window must show the old value again.
        if k == "port" and v == 47999: inv.return_dbus_error(BUS + ".Error.InvalidArgument", "port: value out of range")
        else: SETTINGS[k] = GLib.Variant(params.get_child_value(1).get_variant().get_type_string(), v); inv.return_value(None)
    elif method == "GetSettings":
        inv.return_value(GLib.Variant("(a{sv})", (SETTINGS,)))
    elif method == "GetDeviceLimits":
        inv.return_value(GLib.Variant("(a{s(ut)})", (LIMITS,)))
    elif method == "SetDeviceLimit":
        d, h, b = params.unpack(); log("limit %s %d %d" % (d, h, b))
        # 7 Mbit/s is refused: the window must show the limit of the daemon again.
        if b == 7000000: inv.return_dbus_error(BUS + ".Error.InvalidArgument", "max_bitrate: value out of range")
        else: LIMITS[d] = (h, b); inv.return_value(None)
    elif method == "AddDevice":
        a, = params.unpack(); log("add %s" % a); inv.return_value(GLib.Variant("(s)", ("manual:" + a,)))
        # As the daemon: the new device is in the list, and DevicesChanged follows.
        ADDED.append(("manual:" + a, a, "unknown", [a], False))
        conn.emit_signal(None, PATH, "io.github.wireless_cable.Sjurygg.Daemon1", "DevicesChanged", None)
    elif method == "RemoveDevice":
        d, = params.unpack(); log("remove %s" % d); inv.return_value(None)
    elif method == "OpenFirewallPort":
        log("open port %s" % _p); o = os.environ.get("FAKE_OPEN", "true"); r = GLib.Variant("(b)", (o.endswith("true"),))
        if o.startswith("slow"):
            # FAKE_OPEN=slowtrue|slowfalse: an ItemFailed comes 1 s into the call, and the answer comes 4 s later.
            GLib.timeout_add_seconds(1, lambda: conn.emit_signal(None, SPATH, SI, "Error", GLib.Variant("(sas)", ("ItemFailed", ["x"]))) and False)
            GLib.timeout_add_seconds(4, lambda: inv.return_value(r) and False)
        else:
            inv.return_value(r)
    elif method == "GetManagedObjects":
        inv.return_value(GLib.Variant("(a{oa{sa{sv}}})", ({SPATH: {SI: PROPS}},)))
    else:
        inv.return_value(None)
def sget(conn, _s, _p, _i, prop): return PROPS[prop]
def acq(conn, _n):
    for i in Gio.DBusNodeInfo.new_for_xml(XML).interfaces: conn.register_object(PATH, i, call, None, None)
    conn.register_object(SPATH, Gio.DBusNodeInfo.new_for_xml(SXML).interfaces[0], call, sget, None)
    # FAKE_ERROR="code,arg,…": the session sends this Error signal 5 s after the start (REQ-NET-011 check).
    if os.environ.get("FAKE_ERROR"):
        code, *args = os.environ["FAKE_ERROR"].split(",")
        GLib.timeout_add_seconds(5, lambda: conn.emit_signal(None, SPATH, SI, "Error", GLib.Variant("(sas)", (code, args))) and False)
Gio.bus_own_name(Gio.BusType.SESSION, BUS, Gio.BusNameOwnerFlags.NONE, acq, None, None)
GLib.MainLoop().run()
