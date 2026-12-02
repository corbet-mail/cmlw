import base64
import importlib.util
import json
import os
import sys
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, HTTPServer

spec = importlib.util.spec_from_file_location("sync", os.path.join(os.path.dirname(__file__), "sync.py"))
sync = importlib.util.module_from_spec(spec)
spec.loader.exec_module(sync)


class FakeApi:
    def __init__(self, fail=False):
        self.blobs, self.fail = [], fail

    def write(self, blob):
        if self.fail:
            raise OSError("down")
        self.blobs.append(blob)


def put(root, name, data=b"x"):
    p = os.path.join(root, name)
    os.makedirs(os.path.dirname(p), exist_ok=True)
    with open(p, "wb") as f:
        f.write(data)


class SnapshotTests(unittest.TestCase):
    def test_deterministic_and_matches_archive_checksum(self):
        with tempfile.TemporaryDirectory() as d:
            put(d, "a.json", b"1")
            put(d, "sub/b.json", b"22")
            os.symlink(os.path.join(d, "a.json"), os.path.join(d, "link"))
            c1, blob1, n1 = sync.snapshot(d)
            c2, blob2, n2 = sync.snapshot(d)
            self.assertEqual((c1, blob1, n1), (c2, blob2, n2))
            self.assertEqual(n1, 2)  # the symlink is skipped
            self.assertEqual(sync.checksum_of_archive(blob1), c1)

    def test_content_change_changes_checksum(self):
        with tempfile.TemporaryDirectory() as d:
            put(d, "a", b"1")
            before = sync.snapshot(d)[0]
            put(d, "a", b"2")
            self.assertNotEqual(before, sync.snapshot(d)[0])


class StepTests(unittest.TestCase):
    def test_empty_directory_writes_nothing(self):
        with tempfile.TemporaryDirectory() as d:
            api = FakeApi()
            self.assertEqual(sync.step(api, d, "old", 10**6), "old")
            self.assertEqual(api.blobs, [])

    def test_writes_on_change_then_is_quiet(self):
        with tempfile.TemporaryDirectory() as d:
            put(d, "a", b"1")
            api = FakeApi()
            digest = sync.step(api, d, None, 10**6)
            self.assertEqual(len(api.blobs), 1)
            self.assertEqual(sync.step(api, d, digest, 10**6), digest)
            self.assertEqual(len(api.blobs), 1)

    def test_refuses_over_limit(self):
        with tempfile.TemporaryDirectory() as d:
            put(d, "a", os.urandom(4096))
            api = FakeApi()
            self.assertEqual(sync.step(api, d, "old", 100), "old")
            self.assertEqual(api.blobs, [])

    def test_write_failure_keeps_old_checksum(self):
        with tempfile.TemporaryDirectory() as d:
            put(d, "a")
            self.assertEqual(sync.step(FakeApi(fail=True), d, "old", 10**6), "old")


class Handler(BaseHTTPRequestHandler):
    log = []

    def _do(self):
        n = int(self.headers.get("Content-Length") or 0)
        Handler.log.append((self.command, self.path, self.headers.get("Authorization"), self.headers.get("Content-Type"), self.rfile.read(n)))
        body = json.dumps({"data": {"data.tgz": base64.b64encode(b"zz").decode()}}).encode()
        self.send_response(200)
        self.end_headers()
        self.wfile.write(body)

    do_GET = do_PATCH = _do

    def log_message(self, *a):
        pass


class ApiTests(unittest.TestCase):
    def test_read_and_merge_patch(self):
        srv = HTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        try:
            with tempfile.NamedTemporaryFile("w") as tok:
                tok.write("tkn\n")
                tok.flush()
                api = sync.Api(f"http://127.0.0.1:{srv.server_port}", tok.name, None, "ns", "nm")
                self.assertEqual(api.read(), b"zz")
                api.write(b"blob")
        finally:
            srv.shutdown()
        get, patch = Handler.log
        self.assertEqual(get[:3], ("GET", "/api/v1/namespaces/ns/secrets/nm", "Bearer tkn"))
        self.assertEqual(patch[0:2], ("PATCH", "/api/v1/namespaces/ns/secrets/nm"))
        self.assertEqual(patch[3], "application/merge-patch+json")
        self.assertEqual(json.loads(patch[4]), {"data": {"data.tgz": base64.b64encode(b"blob").decode()}})


if __name__ == "__main__":
    unittest.main()
