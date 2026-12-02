#!/usr/bin/env python3
"""Keeps a durable copy of Bulwark's settings directory in one Kubernetes Secret.

Every INTERVAL seconds it computes a checksum over the sorted file list and contents of DATA_DIR. When the checksum differs from the one last
written (or restored), it writes a tar.gz of the directory into key data.tgz of Secret NAME in namespace NAMESPACE with ONE merge PATCH (atomic on
the API server). It never creates or deletes the Secret (the Secret is shipped empty by the manifest), never writes an archive of zero files,
and refuses, loudly, when the base64 value would exceed MAX_ENCODED bytes (the object limit is 1 MiB; nothing is truncated).
Logs one line per write (size and file count only), plus start-up and refusal lines. No file name or content is ever logged.
Environment: DATA_DIR, NAME, NAMESPACE, INTERVAL (s), MAX_ENCODED, TOKEN_FILE, CA_FILE, API_URL (default https://$KUBERNETES_SERVICE_HOST:$KUBERNETES_SERVICE_PORT).
Run with --once to do a single pass (tests)."""
import base64
import gzip
import hashlib
import io
import json
import os
import ssl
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


def step(api, root, last, max_encoded):
    """One pass; returns the checksum now durable (or the old one when nothing was written)."""
    digest, blob, count = snapshot(root)
    if digest == last:
        return last
    if count == 0:
        log("bulwark-settings-sync: the data directory holds no files; nothing written (an empty copy would erase the durable one)")
        return last
    encoded = (len(blob) + 2) // 3 * 4
    if encoded > max_encoded:
        log(f"bulwark-settings-sync: REFUSED, the archive is {len(blob)} bytes ({encoded} base64) over the {max_encoded} limit; the Secret is unchanged and settings are NOT durable until this is fixed")
        return last
    try:
        api.write(blob)
    except Exception as e:  # keep running: the next pass retries
        log(f"bulwark-settings-sync: write failed ({type(e).__name__}); will retry")
        return last
    log(f"bulwark-settings-sync: wrote {len(blob)} bytes, {count} files")
    return digest


def main():
    env = os.environ.get
    root = env("DATA_DIR", "/app/data")
    host = env("KUBERNETES_SERVICE_HOST", "")
    if ":" in host:
        host = f"[{host}]"
    api = Api(env("API_URL") or f"https://{host}:{env('KUBERNETES_SERVICE_PORT', '443')}",
              env("TOKEN_FILE", "/sa/token"), env("CA_FILE", "/sa/ca.crt"), env("NAMESPACE", "mail"), env("NAME", "bulwark-settings"))
    interval = float(env("INTERVAL", "60"))
    max_encoded = int(env("MAX_ENCODED", str(900 * 1024)))
    last = None
    try:
        stored = api.read()
        if stored:
            last = checksum_of_archive(stored)
    except Exception as e:
        log(f"bulwark-settings-sync: could not read the Secret ({type(e).__name__}); will write on the first change")
    log("bulwark-settings-sync: started; the Secret " + ("holds a copy" if last else "is empty"))
    once = "--once" in sys.argv
    while True:
        last = step(api, root, last, max_encoded)
        if once:
            return
        time.sleep(interval)


if __name__ == "__main__":
    main()
