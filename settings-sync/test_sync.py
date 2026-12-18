import base64
import importlib.util
import io
import json
import os
import sys
import shutil
import tempfile
import threading
import time
import unittest
from unittest import mock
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


class FakeWatcher:
    """Scripted watcher on a fake clock. script items are (seconds until the event, result of wait)."""

    def __init__(self, script):
        self.script, self.now, self.timeouts = list(script), 0.0, []

    def wait(self, timeout):
        self.timeouts.append(timeout)
        dt, result = self.script[0]
        if timeout is not None and dt >= timeout:
            self.script[0] = (dt - timeout, result)  # the timeout came first; the event is still ahead
            self.now += timeout
            return False
        self.script.pop(0)
        self.now += dt
        return result


def run_loop(script, debounce=2.0, retry_after=60.0, max_wait=30.0, results=None):
    w = FakeWatcher(script)
    passes = []
    answers = list(results or [])

    def do_pass():
        passes.append(w.now)
        return answers.pop(0) if answers else True

    sync.watch_loop(w, do_pass, debounce, retry_after, max_wait, clock=lambda: w.now)
    return w, passes


class WatchLoopTests(unittest.TestCase):
    def test_idle_blocks_without_a_timeout_and_never_acts(self):
        w, passes = run_loop([(3600.0, None)])  # an hour with no event
        self.assertEqual(passes, [0.0])  # only the pass at start
        self.assertEqual(w.timeouts, [None])  # no 60 s wake-up

    def test_one_event_gives_one_pass_after_the_debounce(self):
        w, passes = run_loop([(5.0, True), (10.0, None)])
        self.assertEqual(passes, [0.0, 7.0])  # the pass at start; event at 5 s, passes after 2 s of quiet
        self.assertEqual(w.timeouts, [None, 2.0, None])

    def test_a_burst_gives_one_pass(self):
        w, passes = run_loop([(1.0, True)] + [(0.5, True)] * 9 + [(10.0, None)])
        self.assertEqual(len(passes), 2)  # the pass at start and one for the burst
        self.assertEqual(passes[1], 1.0 + 4.5 + 2.0)  # last event at 5.5 s, plus the quiet period

    def test_an_endless_stream_still_gets_a_pass(self):
        w, passes = run_loop([(1.0, True)] * 40 + [(100.0, None)], max_wait=5.0)
        self.assertEqual(passes[1], 1.0 + 5.0)  # first event at 1 s, forced at 5 s later
        self.assertGreater(len(passes), 2)

    def test_failed_write_is_retried_after_retry_after_then_stops(self):
        w, passes = run_loop([(1.0, True), (500.0, None)], retry_after=60.0, results=[True, False, True])
        self.assertEqual(passes, [0.0, 3.0, 63.0])
        self.assertEqual(w.timeouts, [None, 2.0, 60.0, None])

    def test_a_failed_pass_at_start_is_retried_without_any_event(self):
        w, passes = run_loop([(500.0, None)], retry_after=60.0, results=[False, True])
        self.assertEqual(passes, [0.0, 60.0])  # no event at all: the retry alone runs the second pass
        self.assertEqual(w.timeouts, [60.0, None])

    def test_a_failed_pass_at_start_keeps_retrying_until_it_works(self):
        w, passes = run_loop([(900.0, None)], retry_after=60.0, results=[False, False, False, True])
        self.assertEqual(passes, [0.0, 60.0, 120.0, 180.0])


class WatcherTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.d = os.path.join(self.tmp.name, "data")
        os.makedirs(os.path.join(self.d, "sub"))
        put(self.d, "a", b"1")
        self.w = sync.Watcher(self.d)
        self.addCleanup(self.tmp.cleanup)
        self.addCleanup(self.w.close)

    def test_no_change_no_event(self):
        self.assertFalse(self.w.wait(0.3))

    def test_write_create_delete_and_rename_are_seen(self):
        put(self.d, "a", b"2")
        self.assertTrue(self.w.wait(2))
        put(self.d, "new", b"x")
        self.assertTrue(self.w.wait(2))
        os.rename(os.path.join(self.d, "new"), os.path.join(self.d, "moved"))  # moved_from and moved_to
        self.assertTrue(self.w.wait(2))
        os.unlink(os.path.join(self.d, "moved"))
        self.assertTrue(self.w.wait(2))

    def test_existing_and_new_subdirectories_are_watched(self):
        self.w.wait(0.1)
        put(self.d, "sub/f", b"1")
        self.assertTrue(self.w.wait(2))
        os.makedirs(os.path.join(self.d, "deep", "er"))  # a directory created later, and one inside it
        self.assertTrue(self.w.wait(2))
        while self.w.wait(0.2):
            pass
        put(self.d, "deep/f", b"1")
        self.assertTrue(self.w.wait(2))
        while self.w.wait(0.2):
            pass
        put(self.d, "deep/er/g", b"1")
        self.assertTrue(self.w.wait(2))

    def test_renamed_in_directory_is_watched(self):
        other = os.path.join(self.tmp.name, "other")
        os.makedirs(os.path.join(other, "inner"))
        os.rename(other, os.path.join(self.d, "other"))
        self.assertTrue(self.w.wait(2))
        while self.w.wait(0.2):
            pass
        put(self.d, "other/inner/f", b"1")
        self.assertTrue(self.w.wait(2))

    def test_wake_stops_a_blocked_wait(self):
        threading.Timer(0.1, self.w.wake).start()
        self.assertIsNone(self.w.wait(None))

    def test_losing_the_directory_raises(self):
        shutil.rmtree(self.d)
        with self.assertRaises(sync.WatchLost):
            for _ in range(5):
                self.w.wait(2)

    def test_missing_directory_fails_to_start(self):
        with self.assertRaises(OSError):
            sync.Watcher(os.path.join(self.tmp.name, "nope"))


class FakeSecretApi:
    def __init__(self, *a, **k):
        self.writes = []

    def read(self):
        return None

    def write(self, blob):
        self.writes.append(blob)


class MainTests(unittest.TestCase):
    """main() end to end with the real watcher and a recorded Secret."""

    def start(self, d, env_extra=None, watcher_cls=None):
        apis, watchers = [], []

        def make_api(*a, **k):
            apis.append(FakeSecretApi())
            return apis[0]

        base = sync.Watcher

        def make_watcher(root):
            w = (watcher_cls or base)(root)
            watchers.append(w)
            return w

        env = {"DATA_DIR": d, "DEBOUNCE": "0.4", "INTERVAL": "60", "API_URL": "http://unused"}
        env.update(env_extra or {})
        patches = [mock.patch.dict(os.environ, env), mock.patch.object(sync, "Api", make_api),
                   mock.patch.object(sync, "Watcher", make_watcher), mock.patch.object(sys, "argv", ["sync.py"])]
        for p in patches:
            p.start()
            self.addCleanup(p.stop)
        t = threading.Thread(target=sync.main, daemon=True)
        t.start()
        return t, apis, watchers

    def test_start_pass_then_one_pass_per_burst_and_none_when_idle(self):
        with tempfile.TemporaryDirectory() as d:
            put(d, "a", b"1")
            t, apis, watchers = self.start(d)
            time.sleep(1.0)
            self.assertEqual(len(apis[0].writes), 1)  # the pass at start
            time.sleep(1.5)
            self.assertEqual(len(apis[0].writes), 1)  # idle: no pass, no write
            for i in range(10):  # a burst of changes
                put(d, "a", b"v%d" % i)
                time.sleep(0.05)
            time.sleep(1.5)
            self.assertEqual(len(apis[0].writes), 2)  # one pass for the whole burst
            put(d, "b/c", b"1")  # a new subdirectory with a file
            time.sleep(1.5)
            self.assertEqual(len(apis[0].writes), 3)
            watchers[0].wake()
            t.join(5)
            self.assertFalse(t.is_alive())

    def test_falls_back_to_the_interval_loop_when_inotify_fails(self):
        class Broken:
            def __init__(self, root):
                raise OSError(24, "too many inotify instances")

        with tempfile.TemporaryDirectory() as d:
            put(d, "a", b"1")
            sleeps = []

            def fake_sleep(seconds):
                sleeps.append(seconds)
                if len(sleeps) == 2:
                    raise KeyboardInterrupt  # ends the loop after two rounds
                put(d, "a", b"changed")

            api = FakeSecretApi()
            out = io.StringIO()
            with mock.patch.dict(os.environ, {"DATA_DIR": d, "INTERVAL": "7", "API_URL": "http://unused"}), \
                    mock.patch.object(sync, "Api", lambda *a, **k: api), mock.patch.object(sync, "Watcher", Broken), \
                    mock.patch.object(sync.time, "sleep", fake_sleep), mock.patch.object(sys, "argv", ["sync.py"]), \
                    mock.patch("sys.stdout", out):
                with self.assertRaises(KeyboardInterrupt):
                    sync.main()
            self.assertEqual(sleeps, [7.0, 7.0])  # INTERVAL is the fallback period
            self.assertEqual(len(api.writes), 2)  # the pass at start, and the one after the first sleep
            self.assertEqual(out.getvalue().count("inotify is not available"), 1)  # logged once

    def test_lost_watch_falls_back_to_the_interval_loop(self):
        class Lost(sync.Watcher):
            def wait(self, timeout):
                raise sync.WatchLost("gone")

        with tempfile.TemporaryDirectory() as d:
            put(d, "a", b"1")
            api = FakeSecretApi()
            out = io.StringIO()
            with mock.patch.dict(os.environ, {"DATA_DIR": d, "INTERVAL": "7", "API_URL": "http://unused"}), \
                    mock.patch.object(sync, "Api", lambda *a, **k: api), mock.patch.object(sync, "Watcher", Lost), \
                    mock.patch.object(sync.time, "sleep", mock.Mock(side_effect=KeyboardInterrupt)), \
                    mock.patch.object(sys, "argv", ["sync.py"]), mock.patch("sys.stdout", out):
                with self.assertRaises(KeyboardInterrupt):
                    sync.main()
            self.assertIn("the watch failed", out.getvalue())
            self.assertEqual(len(api.writes), 1)  # the pass at start is not repeated when the sleep begins

    def test_once_does_one_pass_without_a_watch(self):
        with tempfile.TemporaryDirectory() as d:
            put(d, "a", b"1")
            api = FakeSecretApi()
            with mock.patch.dict(os.environ, {"DATA_DIR": d, "API_URL": "http://unused"}), \
                    mock.patch.object(sync, "Api", lambda *a, **k: api), \
                    mock.patch.object(sync, "Watcher", side_effect=AssertionError("no watch for --once")), \
                    mock.patch.object(sys, "argv", ["sync.py", "--once"]):
                sync.main()
            self.assertEqual(len(api.writes), 1)


if __name__ == "__main__":
    unittest.main()
