#!/usr/bin/env python3
# A stand-in notification server for a test session bus: logs each
# notification and clicks its "accept" action, if it has one.
import sys
import gi
gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib

XML = """<node><interface name="org.freedesktop.Notifications">
<method name="Notify"><arg type="s" direction="in"/><arg type="u" direction="in"/>
<arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="s" direction="in"/>
<arg type="as" direction="in"/><arg type="a{sv}" direction="in"/><arg type="i" direction="in"/>
<arg type="u" direction="out"/></method>
<method name="CloseNotification"><arg type="u" direction="in"/></method>
<method name="GetCapabilities"><arg type="as" direction="out"/></method>
<method name="GetServerInformation"><arg type="s" direction="out"/><arg type="s" direction="out"/>
<arg type="s" direction="out"/><arg type="s" direction="out"/></method>
<signal name="ActionInvoked"><arg type="u"/><arg type="s"/></signal>
<signal name="NotificationClosed"><arg type="u"/><arg type="u"/></signal>
</interface></node>"""
PATH = "/org/freedesktop/Notifications"
IFACE = "org.freedesktop.Notifications"
log = open(sys.argv[1], "a", buffering=1)
count = [0]

def call(conn, sender, path, iface, method, params, inv):
    if method == "Notify":
        app, _, icon, summary, body, actions, hints, _ = params.unpack()
        count[0] += 1
        nid = count[0]
        log.write(f"NOTIFY {nid} app={app} icon={icon} summary={summary!r} body={body!r} "
                  f"actions={actions} hints={sorted(hints)}\n")
        inv.return_value(GLib.Variant("(u)", (nid,)))
        if "accept" in actions:
            def click():
                log.write(f"CLICK {nid} accept\n")
                conn.emit_signal(None, PATH, IFACE, "ActionInvoked", GLib.Variant("(us)", (nid, "accept")))
                conn.emit_signal(None, PATH, IFACE, "NotificationClosed", GLib.Variant("(uu)", (nid, 2)))
                return False
            GLib.timeout_add(500, click)
    elif method == "GetCapabilities":
        inv.return_value(GLib.Variant("(as)", (["actions", "body"],)))
    elif method == "GetServerInformation":
        inv.return_value(GLib.Variant("(ssss)", ("fake", "test", "1", "1.2")))
    else:
        inv.return_value(None)

def acquired(conn, name):
    node = Gio.DBusNodeInfo.new_for_xml(XML)
    conn.register_object(PATH, node.interfaces[0], call, None, None)

Gio.bus_own_name(Gio.BusType.SESSION, IFACE, 0, acquired, None, None)
GLib.MainLoop().run()
