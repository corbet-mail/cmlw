#!/usr/bin/env python3
"""Keeps a durable copy of Bulwark's settings directory in one Kubernetes Secret.

Every INTERVAL seconds it computes a checksum over the sorted file list and contents of DATA_DIR. When the checksum differs from the one last
written (or restored), it writes a tar.gz of the directory into key data.tgz of Secret NAME in namespace NAMESPACE with ONE merge PATCH (atomic on
the API server). It never creates or deletes the Secret (the Secret is shipped empty by the manifest), never writes an archive of zero files,
and refuses, loudly, when the base64 value would exceed MAX_ENCODED bytes (the object limit is 1 MiB; nothing is truncated).
Logs one line per write (size and file count only), plus start-up and refusal lines. No file name or content is ever logged.
If inotify is unavailable or the watch is lost (init fails, watch limit, directory replaced), it logs once and falls back to a pass every INTERVAL seconds, as before. After a failed write it retries after INTERVAL seconds.
Environment: DATA_DIR, NAME, NAMESPACE, DEBOUNCE (s, default 2), INTERVAL (s, default 60; the fallback and retry period), MAX_ENCODED, TOKEN_FILE, CA_FILE, API_URL (default https://$KUBERNETES_SERVICE_HOST:$KUBERNETES_SERVICE_PORT).
Run with --once to do a single pass (tests)."""
import base64
import ctypes
import gzip
import hashlib
import io
import json
import os
import select
import ssl
import struct
import sys
import tarfile
import time
import urllib.request

sys.dont_write_bytecode = True
KEY = "data.tgz"


def log(msg):
    print(msg, flush=True)


def files_of(root):
    out = []
    for base, dirs, names in os.walk(root):
        dirs.sort()
        for n in sorted(names):
            p = os.path.join(base, n)
            if os.path.isfile(p) and not os.path.islink(p):
                out.append(os.path.relpath(p, root))
    return sorted(out)


def snapshot(root):
    """(checksum, tar.gz bytes, file count) of the directory; the archive is deterministic (no mtimes, sorted)."""
    names = files_of(root)
    h = hashlib.sha256()
    raw = io.BytesIO()
    with tarfile.open(fileobj=raw, mode="w", format=tarfile.PAX_FORMAT) as tar:
        for n in names:
            with open(os.path.join(root, n), "rb") as f:
                data = f.read()
            h.update(n.encode() + b"\0" + hashlib.sha256(data).digest())
            ti = tarfile.TarInfo(n)
            ti.size = len(data)
            ti.mode = 0o600
            ti.mtime = 0
            tar.addfile(ti, io.BytesIO(data))
    return h.hexdigest(), gzip.compress(raw.getvalue(), mtime=0), len(names)


def checksum_of_archive(blob):
    """Checksum, in snapshot()'s definition, of a tar.gz that snapshot() or the seed wrote."""
    h = hashlib.sha256()
    items = []
    with tarfile.open(fileobj=io.BytesIO(blob), mode="r:gz") as tar:
        for m in tar.getmembers():
            if m.isfile():
                items.append((os.path.normpath(m.name), tar.extractfile(m).read()))
    for n, data in sorted(items):
        h.update(n.encode() + b"\0" + hashlib.sha256(data).digest())
    return h.hexdigest()


class Api:
    def __init__(self, url, token_file, ca_file, namespace, name):
        self.url, self.token_file = url, token_file
        self.path = f"/api/v1/namespaces/{namespace}/secrets/{name}"
        self.ctx = ssl.create_default_context(cafile=ca_file) if ca_file and url.startswith("https") else None

    def call(self, method, body=None, ctype="application/json"):
        with open(self.token_file) as f:
            token = f.read().strip()
        req = urllib.request.Request(self.url + self.path, method=method, data=body)
        req.add_header("Authorization", "Bearer " + token)
        req.add_header("Accept", "application/json")
        if body is not None:
            req.add_header("Content-Type", ctype)
        with urllib.request.urlopen(req, timeout=20, context=self.ctx) as r:
            return json.loads(r.read())

    def read(self):
        value = (self.call("GET").get("data") or {}).get(KEY)
        return base64.b64decode(value) if value else None

    def write(self, blob):
        body = json.dumps({"data": {KEY: base64.b64encode(blob).decode()}}).encode()
        self.call("PATCH", body, "application/merge-patch+json")


def attempt(api, root, last, max_encoded):
    """One pass; returns (checksum now durable, False only when a write failed and should be retried)."""
    digest, blob, count = snapshot(root)
    if digest == last:
        return last, True
    if count == 0:
        log("bulwark-settings-sync: the data directory holds no files; nothing written (an empty copy would erase the durable one)")
        return last, True
    encoded = (len(blob) + 2) // 3 * 4
    if encoded > max_encoded:
        log(f"bulwark-settings-sync: REFUSED, the archive is {len(blob)} bytes ({encoded} base64) over the {max_encoded} limit; the Secret is unchanged and settings are NOT durable until this is fixed")
        return last, True
    try:
        api.write(blob)
    except Exception as e:  # keep running: the next pass retries
        log(f"bulwark-settings-sync: write failed ({type(e).__name__}); will retry")
        return last, False
    log(f"bulwark-settings-sync: wrote {len(blob)} bytes, {count} files")
    return digest, True


def step(api, root, last, max_encoded):
    """One pass; returns the checksum now durable (or the old one when nothing was written)."""
    return attempt(api, root, last, max_encoded)[0]


# --- change detection: inotify through ctypes (standard library only) -------------------------------------------------

IN_MODIFY, IN_CLOSE_WRITE, IN_MOVED_FROM, IN_MOVED_TO = 0x2, 0x8, 0x40, 0x80
IN_CREATE, IN_DELETE, IN_DELETE_SELF, IN_MOVE_SELF = 0x100, 0x200, 0x400, 0x800
IN_Q_OVERFLOW, IN_IGNORED, IN_ISDIR = 0x4000, 0x8000, 0x40000000
IN_ONLYDIR, IN_DONT_FOLLOW = 0x01000000, 0x02000000
WATCH_MASK = (IN_MODIFY | IN_CLOSE_WRITE | IN_MOVED_FROM | IN_MOVED_TO | IN_CREATE | IN_DELETE
              | IN_DELETE_SELF | IN_MOVE_SELF | IN_ONLYDIR | IN_DONT_FOLLOW)
EVENT_HEAD = struct.Struct("iIII")  # struct inotify_event: wd, mask, cookie, len (then len bytes of name)
MAX_WAIT = 30.0  # a steady stream of events still gets a pass at least this often


class WatchLost(Exception):
    """The inotify watch cannot be relied on any more; the caller falls back to the interval loop."""


class Watcher:
    """Recursive inotify watch of a directory. wait(timeout) returns True when something changed, False on timeout."""

    def __init__(self, root):
        libc = ctypes.CDLL(None, use_errno=True)
        self._add = libc.inotify_add_watch
        self._add.argtypes = [ctypes.c_int, ctypes.c_char_p, ctypes.c_uint32]
        self.root = os.path.abspath(root)
        self.fd = libc.inotify_init1(os.O_NONBLOCK | os.O_CLOEXEC)
        if self.fd < 0:
            e = ctypes.get_errno()
            raise OSError(e, "inotify_init1: " + os.strerror(e))
        self._wake_r, self._wake_w = os.pipe()
        self.paths = {}  # watch descriptor -> directory path
        try:
            self._add_tree(self.root)
        except BaseException:
            self.close()
            raise

    def _add_dir(self, path):
        wd = self._add(self.fd, os.fsencode(path), WATCH_MASK)
        if wd < 0:
            e = ctypes.get_errno()
            raise OSError(e, f"inotify_add_watch: {os.strerror(e)}")
        self.paths[wd] = path

    def _add_tree(self, top):
        self._add_dir(top)
        for base, dirs, _ in os.walk(top):
            for d in dirs:
                p = os.path.join(base, d)
                if not os.path.islink(p):
                    self._add_dir(p)

    def wake(self):
        """Makes a blocked wait() return None (used to stop the loop)."""
        os.write(self._wake_w, b"x")

    def wait(self, timeout):
        """True: a relevant event arrived. False: timeout. None: wake() was called."""
        ready = select.select([self.fd, self._wake_r], [], [], timeout)[0]
        if self._wake_r in ready:
            os.read(self._wake_r, 4096)
            return None
        if self.fd not in ready:
            return False
        try:
            data = os.read(self.fd, 65536)
        except BlockingIOError:
            return False
        changed = False
        pos = 0
        while pos + EVENT_HEAD.size <= len(data):
            wd, mask, _, n = EVENT_HEAD.unpack_from(data, pos)
            name = data[pos + EVENT_HEAD.size:pos + EVENT_HEAD.size + n].split(b"\0", 1)[0]
            pos += EVENT_HEAD.size + n
            parent = self.paths.get(wd)
            if mask & IN_Q_OVERFLOW:
                changed = True  # events were lost: assume a change, the checksum decides
                continue
            if mask & IN_IGNORED:
                self.paths.pop(wd, None)
                if parent == self.root:
                    raise WatchLost("the watch of the data directory itself is gone")
                continue
            if mask & (IN_DELETE_SELF | IN_MOVE_SELF) and parent == self.root:
                raise WatchLost("the data directory was removed or moved")
            changed = True
            if mask & IN_ISDIR and mask & (IN_CREATE | IN_MOVED_TO) and parent is not None:
                sub = os.path.join(parent, os.fsdecode(name))
                if not os.path.islink(sub) and os.path.isdir(sub):
                    self._add_tree(sub)  # files already inside are covered by the pass that follows the debounce
        return changed

    def close(self):
        for fd in (self.fd, self._wake_r, self._wake_w):
            try:
                os.close(fd)
            except OSError:
                pass


def watch_loop(watcher, do_pass, debounce, retry_after, max_wait=MAX_WAIT, clock=time.monotonic):
    """Runs do_pass() once at start, then once after each burst of events (debounce seconds of quiet, at most max_wait
    seconds after the first event of the burst). A pass that reports a failed write (returns False), the one at start
    included, is run again after retry_after seconds. Blocks without any timeout while there is nothing to do.
    Returns when watcher.wait() returns None."""
    first = last_event = retry_at = None
    if not do_pass():
        retry_at = clock() + retry_after
    while True:
        now = clock()
        deadlines = []
        if first is not None:
            deadlines.append(min(last_event + debounce, first + max_wait))
        if retry_at is not None:
            deadlines.append(retry_at)
        timeout = max(0.0, min(deadlines) - now) if deadlines else None
        got = watcher.wait(timeout)
        if got is None:
            return
        now = clock()
        if got:
            if first is None:
                first = now
            last_event = now
            continue
        due_burst = first is not None and now >= min(last_event + debounce, first + max_wait)
        due_retry = retry_at is not None and now >= retry_at
        if due_burst or due_retry:
            first = last_event = retry_at = None
            if not do_pass():
                retry_at = clock() + retry_after


def poll_loop(do_pass, interval):
    while True:
        do_pass()
        time.sleep(interval)


def main():
    env = os.environ.get
    root = env("DATA_DIR", "/app/data")
    host = env("KUBERNETES_SERVICE_HOST", "")
    if ":" in host:
        host = f"[{host}]"
    api = Api(env("API_URL") or f"https://{host}:{env('KUBERNETES_SERVICE_PORT', '443')}",
              env("TOKEN_FILE", "/sa/token"), env("CA_FILE", "/sa/ca.crt"), env("NAMESPACE", "mail"), env("NAME", "bulwark-settings"))
    interval = float(env("INTERVAL", "60"))
    debounce = float(env("DEBOUNCE", "2"))
    max_encoded = int(env("MAX_ENCODED", str(900 * 1024)))
    once = "--once" in sys.argv
    watcher = None
    if not once:
        try:  # the watch comes before the first pass so no change falls between the two
            watcher = Watcher(root)
        except Exception as e:
            log(f"bulwark-settings-sync: inotify is not available ({type(e).__name__}: {e}); checking every {interval:g} s instead")
    last = None
    try:
        stored = api.read()
        if stored:
            last = checksum_of_archive(stored)
    except Exception as e:
        log(f"bulwark-settings-sync: could not read the Secret ({type(e).__name__}); will write on the first change")
    log("bulwark-settings-sync: started; the Secret " + ("holds a copy" if last else "is empty"))

    def do_pass():
        nonlocal last
        try:
            last, ok = attempt(api, root, last, max_encoded)
        except OSError as e:  # a file vanished while it was read; its own event or the retry runs the next pass
            log(f"bulwark-settings-sync: could not read the data directory ({type(e).__name__}); will retry")
            return False
        return ok

    if once:
        do_pass()
        return
    if watcher is not None:
        log(f"bulwark-settings-sync: watching the data directory for changes (inotify, {debounce:g} s debounce)")
        try:
            watch_loop(watcher, do_pass, debounce, interval)  # runs the pass at start
            return
        except (WatchLost, OSError) as e:
            log(f"bulwark-settings-sync: the watch failed ({type(e).__name__}: {e}); checking every {interval:g} s instead")
        finally:
            watcher.close()
    poll_loop(do_pass, interval)


if __name__ == "__main__":
    main()
