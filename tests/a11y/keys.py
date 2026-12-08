# MV-L10N-010 tool. Sends key taps to the X display of DISPLAY through XTest. argv: X keysym names, e.g. Tab Return.
import ctypes, sys, time
x = ctypes.cdll.LoadLibrary("libX11.so.6"); t = ctypes.cdll.LoadLibrary("libXtst.so.6")
x.XOpenDisplay.restype = ctypes.c_void_p
d = x.XOpenDisplay(None)
x.XStringToKeysym.restype = ctypes.c_ulong
for name in sys.argv[1:]:
    kc = x.XKeysymToKeycode(ctypes.c_void_p(d), x.XStringToKeysym(name.encode()))
    t.XTestFakeKeyEvent(ctypes.c_void_p(d), kc, 1, 0); t.XTestFakeKeyEvent(ctypes.c_void_p(d), kc, 0, 0)
    x.XFlush(ctypes.c_void_p(d)); time.sleep(0.3)
