# MV-L10N-010 tool (REQ-L10N-010). Prints the focused AT-SPI element of sjurygg-gtk at the start, then presses
# argv[1] times the key argv[2] (default Tab) with keys.py and prints the focused element after each press.
# run.sh starts it on Xvfb; alone: python3 -I tests/a11y/focus.py 10 [KEY] (needs DISPLAY and the a11y bus).
import sys, subprocess, gi
gi.require_version("Atspi", "2.0")
from gi.repository import Atspi
def find(a):
    st = a.get_state_set()
    if st.contains(Atspi.StateType.FOCUSED):
        return a
    for i in range(a.get_child_count()):
        r = find(a.get_child_at_index(i))
        if r: return r
desk = Atspi.get_desktop(0)
key = sys.argv[2] if len(sys.argv) > 2 else "Tab"
for n in range(-1, int(sys.argv[1])):
    if n >= 0:
        subprocess.run([sys.executable, "-I", sys.argv[0].replace("focus.py", "keys.py"), key])
    hit = None
    for i in range(desk.get_child_count()):
        app = desk.get_child_at_index(i)
        if app and "sjurygg" in (app.get_name() or ""):
            hit = find(app) or hit
    print("%s %d: %s" % ("start" if n < 0 else key, n + 1, "%s %r" % (hit.get_role_name(), hit.get_name()) if hit else "none"))
