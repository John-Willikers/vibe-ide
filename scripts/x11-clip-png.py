#!/usr/bin/env python3
"""Own the X11 CLIPBOARD and serve a PNG as `image/png` (like `xclip
-selection clipboard -t image/png -i FILE`, which the screenshot boxes
don't have). For the *-shot.sh scripts: Ctrl+V in the app then pastes
the picture.

usage: scripts/x11-clip-png.py FILE.png   (uses $DISPLAY; runs until
another client takes the clipboard or it is killed)

Only libX11 through ctypes; keep the PNG small (no INCR transfers).
"""

import ctypes
import ctypes.util
import sys

PNG = open(sys.argv[1], "rb").read()

x = ctypes.cdll.LoadLibrary(ctypes.util.find_library("X11") or "libX11.so.6")
ulong, long_, c_int, ptr = ctypes.c_ulong, ctypes.c_long, ctypes.c_int, ctypes.c_void_p

x.XOpenDisplay.restype = ptr
x.XOpenDisplay.argtypes = [ctypes.c_char_p]
x.XDefaultRootWindow.restype = ulong
x.XDefaultRootWindow.argtypes = [ptr]
x.XCreateSimpleWindow.restype = ulong
x.XCreateSimpleWindow.argtypes = [ptr, ulong, c_int, c_int, ctypes.c_uint, ctypes.c_uint,
                                  ctypes.c_uint, ulong, ulong]
x.XInternAtom.restype = ulong
x.XInternAtom.argtypes = [ptr, ctypes.c_char_p, c_int]
x.XSetSelectionOwner.argtypes = [ptr, ulong, ulong, ulong]
x.XGetSelectionOwner.restype = ulong
x.XGetSelectionOwner.argtypes = [ptr, ulong]
x.XNextEvent.argtypes = [ptr, ptr]
x.XChangeProperty.argtypes = [ptr, ulong, ulong, ulong, c_int, c_int, ptr, c_int]
x.XSendEvent.argtypes = [ptr, ulong, c_int, long_, ptr]
x.XFlush.argtypes = [ptr]


class SelectionRequest(ctypes.Structure):
    _fields_ = [("type", c_int), ("serial", ulong), ("send_event", c_int), ("display", ptr),
                ("owner", ulong), ("requestor", ulong), ("selection", ulong),
                ("target", ulong), ("property", ulong), ("time", ulong)]


class SelectionNotify(ctypes.Structure):
    _fields_ = [("type", c_int), ("serial", ulong), ("send_event", c_int), ("display", ptr),
                ("requestor", ulong), ("selection", ulong), ("target", ulong),
                ("property", ulong), ("time", ulong)]


class Event(ctypes.Union):
    _fields_ = [("type", c_int), ("req", SelectionRequest), ("notify", SelectionNotify),
                ("pad", long_ * 24)]


SELECTION_CLEAR, SELECTION_REQUEST, SELECTION_NOTIFY = 29, 30, 31
XA_ATOM = 4

dpy = x.XOpenDisplay(None)
if not dpy:
    sys.exit("x11-clip-png: can't open the display")
win = x.XCreateSimpleWindow(dpy, x.XDefaultRootWindow(dpy), 0, 0, 1, 1, 0, 0, 0)
clipboard = x.XInternAtom(dpy, b"CLIPBOARD", 0)
targets = x.XInternAtom(dpy, b"TARGETS", 0)
png = x.XInternAtom(dpy, b"image/png", 0)
x.XSetSelectionOwner(dpy, clipboard, win, 0)
if x.XGetSelectionOwner(dpy, clipboard) != win:
    sys.exit("x11-clip-png: couldn't take the clipboard")
x.XFlush(dpy)
print("x11-clip-png: serving", len(PNG), "bytes", flush=True)

data = ctypes.create_string_buffer(PNG, len(PNG))
offered = (ulong * 2)(targets, png)
ev = Event()
while True:
    x.XNextEvent(dpy, ctypes.byref(ev))
    if ev.type == SELECTION_CLEAR:
        break
    if ev.type != SELECTION_REQUEST:
        continue
    r = ev.req
    prop = r.property or r.target
    if r.target == targets:
        x.XChangeProperty(dpy, r.requestor, prop, XA_ATOM, 32, 0, ctypes.cast(offered, ptr), 2)
    elif r.target == png:
        x.XChangeProperty(dpy, r.requestor, prop, png, 8, 0, ctypes.cast(data, ptr), len(PNG))
    else:
        prop = 0  # refused
    out = Event()  # a whole XEvent: XSendEvent may read that much
    out.notify = SelectionNotify(SELECTION_NOTIFY, 0, 1, dpy, r.requestor, r.selection,
                                 r.target, prop, r.time)
    x.XSendEvent(dpy, r.requestor, 0, 0, ctypes.byref(out))
    x.XFlush(dpy)
