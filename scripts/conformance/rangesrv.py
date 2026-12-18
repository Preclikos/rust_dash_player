"""Minimal static file server with HTTP Range support (DASH SegmentBase needs it).

Usage: rangesrv.py [port] [root-dir] [--shape HI_KBPS:LO_KBPS:PERIOD_S]

--shape throttles the whole server like one network link that alternates
between HI and LO kbit/s every PERIOD_S seconds (starting with HI), shared by
all connections: an ABR test bed for a fluctuating connection.
"""
import os, re, sys, threading, time
import mimetypes
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

POSITIONAL = [a for a in sys.argv[1:] if not a.startswith("--") and not re.match(r"^\d+:\d+:\d+$", a)]
ROOT = os.path.abspath(POSITIONAL[1]) if len(POSITIONAL) > 1 else os.getcwd()

SHAPE = None
if "--shape" in sys.argv:
    hi, lo, period = (float(x) for x in sys.argv[sys.argv.index("--shape") + 1].split(":"))
    SHAPE = (hi * 1000 / 8, lo * 1000 / 8, period)
T0 = time.monotonic()
_link_lock = threading.Lock()
_link_free_at = [T0]


def pace(nbytes):
    """Book `nbytes` on the shared link and sleep until they have 'passed'."""
    if SHAPE is None:
        return
    hi, lo, period = SHAPE
    with _link_lock:
        start = max(time.monotonic(), _link_free_at[0])
        rate = hi if int((start - T0) / period) % 2 == 0 else lo
        _link_free_at[0] = start + nbytes / rate
        done = _link_free_at[0]
    delay = done - time.monotonic()
    if delay > 0:
        time.sleep(delay)

class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def do_GET(self):
        path = os.path.join(ROOT, urllib.parse.unquote(self.path.lstrip("/").split("?")[0]))
        if not os.path.isfile(path):
            self.send_error(404)
            return
        size = os.path.getsize(path)
        rng = self.headers.get("Range")
        start, end = 0, size - 1
        status = 200
        if rng:
            m = re.match(r"bytes=(\d*)-(\d*)", rng)
            if m:
                if m.group(1):
                    start = int(m.group(1))
                    end = int(m.group(2)) if m.group(2) else size - 1
                elif m.group(2):
                    start = size - int(m.group(2))
                status = 206
        end = min(end, size - 1)
        length = end - start + 1
        self.send_response(status)
        # A page served from here must run its scripts / stylesheets.
        self.send_header("Content-Type", mimetypes.guess_type(path)[0] or "application/octet-stream")
        self.send_header("Accept-Ranges", "bytes")
        self.send_header("Content-Length", str(length))
        # One request per connection: with keep-alive, a pooled connection the
        # server side had already dropped surfaces in the client as "error
        # sending request" (seen with reqwest on Windows, WinError 10054).
        self.send_header("Connection", "close")
        self.close_connection = True
        if status == 206:
            self.send_header("Content-Range", f"bytes {start}-{end}/{size}")
        self.end_headers()
        with open(path, "rb") as f:
            f.seek(start)
            remaining = length
            while remaining > 0:
                chunk = f.read(min(65536, remaining))
                if not chunk:
                    break
                pace(len(chunk))
                self.wfile.write(chunk)
                remaining -= len(chunk)

    def log_message(self, *a):
        pass

if __name__ == "__main__":
    port = int(POSITIONAL[0]) if POSITIONAL else 8123
    ThreadingHTTPServer(("127.0.0.1", port), H).serve_forever()
