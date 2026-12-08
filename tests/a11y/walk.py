# MV-L10N-010 tool (REQ-L10N-010). Prints the shown AT-SPI tree of sjurygg-gtk: role, name, description, focusable.
# A control or focusable node without a name has the mark "NONAME". GTK-internal nodes (scroll panes, the box in a
# drop-down button) have the mark too; Tab does not stop on them. run.sh starts it on Xvfb.
import sys, gi
gi.require_version("Atspi", "2.0")
from gi.repository import Atspi
CONTROLS = {"push button", "toggle button", "check box", "radio button", "slider", "combo box", "entry", "text",
            "spin button", "list item", "menu item", "button", "switch", "link", "scroll bar"}
def walk(a, depth):
    try:
        role = a.get_role_name(); name = a.get_name() or ""
        st = a.get_state_set()
        foc = st.contains(Atspi.StateType.FOCUSABLE)
        vis = st.contains(Atspi.StateType.SHOWING)
        flag = "NONAME " if (role in CONTROLS or foc) and vis and not name.strip() else ""
        if vis:
            print("%s%s%s %r%s%s" % ("  " * depth, flag, role, name, " desc=%r" % a.get_description() if a.get_description() else "", " [focusable]" if foc else ""))
        for i in range(a.get_child_count()):
            walk(a.get_child_at_index(i), depth + 1)
    except Exception as e:
        print("  " * depth + "ERR %s" % e)
desk = Atspi.get_desktop(0)
for i in range(desk.get_child_count()):
    app = desk.get_child_at_index(i)
    if app and "sjurygg" in (app.get_name() or ""):
        walk(app, 0)
