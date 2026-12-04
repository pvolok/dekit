"""Interactive terminal activity demo: OSC 9;4 progress, BEL, notifications
(OSC 9 / 777 / 99), OSC 1337 RequestAttention, OSC 7 CWD, and OSC 2 title."""
import base64
import os
import select
import socket
import time

from termlib import *

HELP = [
    "Progress (OSC 9;4):  1 ramp 0..100%   2 error 65%   3 indeterminate (0%)",
    "                     4 paused 40%     5 error unknown   0 clear",
    "Signals:             b bell now       B bell in 3s  (switch away to test sidebar !)",
    "                     n notify now     N notify in 3s (cycles OSC 9 / 777 / 99)",
    "                     a attention now  A attention in 3s (OSC 1337)",
    "Metadata:            c cycle OSC 7 CWD   t cycle OSC 2 title   q quit",
]

HOST = socket.gethostname()
CWDS = [
    "file://%s%s" % (HOST, os.getcwd()),
    "file://%s/tmp" % HOST,
    "file://%s/var/log" % HOST,
]
TITLES = [
    "activity",
    "building workspace...",
    "a-very-long-terminal-title-to-verify-border-progress-stays-visible",
]

events = []
state = {
    "progress": "none",
    "ramp": None,       # current percent 0..=100 while ramping
    "ramp_at": 0.0,
    "delayed": [],      # list of (due_time, kind)
    "notify_kind": 0,
    "cwd_idx": 0,
    "title_idx": 0,
    "osc99_reply": None,
}


def log(kind, text):
    events.append((time.strftime("%H:%M:%S"), kind, text))
    del events[:-12]


def emit_progress(code, val=None, label=""):
    if val is None:
        write(OSC + "9;4;%d" % code + ST)
    else:
        write(OSC + "9;4;%d;%d" % (code, val) + ST)
    state["progress"] = label


def send_notify():
    kind = state["notify_kind"] % 3
    state["notify_kind"] += 1
    if kind == 0:
        write(OSC + "9;OSC 9 notification from term/activity" + ST)
        log("notify", "OSC 9 plain notification")
    elif kind == 1:
        write(OSC + "777;notify;Build finished;All checks passed (OSC 777)" + ST)
        log("notify", "OSC 777 (title='Build finished')")
    else:
        t = base64.b64encode(b"Task complete").decode()
        b = base64.b64encode(b"Chunked critical OSC 99 notification").decode()
        write(
            OSC + "99;i=demo:d=0:p=title:e=1:u=2;" + t + ST
            + OSC + "99;i=demo:d=1:p=body:e=1;" + b + ST
        )
        log("notify", "OSC 99 chunked base64 u=2")


def fire(kind):
    if kind == "bell":
        write("\x07")
        log("bell", "BEL (0x07)")
    elif kind == "notify":
        send_notify()
    elif kind == "attention":
        write(OSC + "1337;RequestAttention=once" + ST)
        log("attn", "OSC 1337 RequestAttention=once")


def draw():
    cols, rows, _, _ = size()
    out = [CSI + "?2026h", CSI + "H"]
    header = " dekit activity demo (%dx%d) " % (cols, rows)
    out.append(CSI + "1;44;97m" + header.ljust(cols) + CSI + "0m\r\n")
    for line in HELP:
        out.append(CSI + "2K" + CSI + "36m" + line[:cols] + CSI + "0m\r\n")
    pending = ", ".join(
        "%s in %.1fs" % (k, max(0.0, due - time.monotonic()))
        for due, k in state["delayed"]
    ) or "none"
    status = "progress: %-18s  delayed: %-24s  osc99: %s" % (
        state["progress"],
        pending,
        state["osc99_reply"] or "(none)",
    )
    out.append(CSI + "2K" + status[:cols] + "\r\n")
    out.append(CSI + "2K" + "-" * cols + "\r\n")
    for ts, kind, text in events:
        color = {
            "prog": "34",
            "bell": "33",
            "notify": "32",
            "attn": "35",
            "cwd": "36",
            "title": "36",
            "reply": "90",
        }.get(kind, "0")
        line = "%s %s%-6s%s %s" % (ts, CSI + color + "m", kind, CSI + "0m", text)
        out.append(CSI + "2K" + line[: cols + 16] + "\r\n")
    used = 1 + len(HELP) + 2 + len(events)
    for _ in range(max(0, rows - used)):
        out.append(CSI + "2K\r\n")
    out.append(CSI + "?2026l")
    write("".join(out))


with Raw():
    write(CSI + "?1049h" + CSI + "?25l")
    write(OSC + "2;" + TITLES[0] + ST)
    write(OSC + "7;" + CWDS[0] + ST)
    # Query OSC 99 notification capabilities.
    write(OSC + "99;i=q1:p=?;" + ST)
    reply = read_available(0.2)
    if reply:
        state["osc99_reply"] = show(reply)
        log("reply", "OSC 99 query -> " + state["osc99_reply"])
    try:
        while True:
            now = time.monotonic()
            if state["ramp"] is not None and now >= state["ramp_at"]:
                pct = state["ramp"]
                if pct <= 100:
                    emit_progress(1, pct, "normal %d%%" % pct)
                    state["ramp"] = pct + 2
                    state["ramp_at"] = now + 0.1
                else:
                    emit_progress(0, None, "none")
                    state["ramp"] = None
                    log("prog", "ramp complete -> cleared (9;4;0)")

            still = []
            for due, kind in state["delayed"]:
                if now >= due:
                    fire(kind)
                else:
                    still.append((due, kind))
            state["delayed"] = still

            draw()

            wait = 0.25
            if state["ramp"] is not None:
                wait = min(wait, max(0.01, state["ramp_at"] - time.monotonic()))
            if state["delayed"]:
                soonest = min(due for due, _ in state["delayed"])
                wait = min(wait, max(0.01, soonest - time.monotonic()))

            ready, _, _ = select.select([0], [], [], wait)
            if not ready:
                continue
            chunk = os.read(0, 64)
            if not chunk:
                break
            for b in chunk:
                if b in (0x03, ord("q")):
                    raise KeyboardInterrupt
                ch = chr(b) if 32 <= b < 127 else ""
                if ch == "1":
                    state["ramp"] = 0
                    state["ramp_at"] = time.monotonic()
                    log("prog", "started 0..100% ramp (OSC 9;4;1)")
                elif ch == "2":
                    state["ramp"] = None
                    emit_progress(2, 65, "error 65%")
                    log("prog", "OSC 9;4;2;65 (error 65%)")
                elif ch == "3":
                    state["ramp"] = None
                    emit_progress(3, None, "indeterminate")
                    log("prog", "OSC 9;4;3 (indeterminate)")
                elif ch == "4":
                    state["ramp"] = None
                    emit_progress(4, 40, "paused 40%")
                    log("prog", "OSC 9;4;4;40 (paused 40%)")
                elif ch == "5":
                    state["ramp"] = None
                    emit_progress(2, None, "error unknown")
                    log("prog", "OSC 9;4;2 (error unknown)")
                elif ch == "0":
                    state["ramp"] = None
                    emit_progress(0, None, "none")
                    log("prog", "OSC 9;4;0 (cleared)")
                elif ch == "b":
                    fire("bell")
                elif ch == "B":
                    state["delayed"].append((time.monotonic() + 3.0, "bell"))
                    log("bell", "scheduled BEL in 3s")
                elif ch == "n":
                    fire("notify")
                elif ch == "N":
                    state["delayed"].append((time.monotonic() + 3.0, "notify"))
                    log("notify", "scheduled notification in 3s")
                elif ch == "a":
                    fire("attention")
                elif ch == "A":
                    state["delayed"].append((time.monotonic() + 3.0, "attention"))
                    log("attn", "scheduled RequestAttention in 3s")
                elif ch == "c":
                    state["cwd_idx"] = (state["cwd_idx"] + 1) % len(CWDS)
                    cwd = CWDS[state["cwd_idx"]]
                    write(OSC + "7;" + cwd + ST)
                    log("cwd", "OSC 7 -> " + cwd)
                elif ch == "t":
                    state["title_idx"] = (state["title_idx"] + 1) % len(TITLES)
                    t = TITLES[state["title_idx"]]
                    write(OSC + "2;" + t + ST)
                    log("title", "OSC 2 -> " + t)
    except KeyboardInterrupt:
        pass
    finally:
        write(OSC + "9;4;0" + ST + CSI + "?25h" + CSI + "?1049l")
