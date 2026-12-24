# cmlw

<!-- ccid:security:begin (rendered by ccid render; do not edit by hand) -->
**Security and dependencies:** watched by Renovate (with OSV vulnerability alerts); an update is merged only when its tests pass. See the [security policy](SECURITY.md).
<!-- ccid:security:end -->

The mail web family. It holds the Bulwark settings sync and the [mail-names Worker](#mail-names-worker).

Bulwark (the webmail) keeps its settings as files in a data directory. The sync keeps a durable copy of that directory in one Kubernetes Secret, so the settings survive a pod restart. It computes a checksum over the sorted file names and contents of `DATA_DIR` once at start, and then whenever the directory changes. When the checksum differs from the one last written (or read back from the Secret at start-up), it writes a deterministic tar.gz of the directory into key `data.tgz` of the Secret with ONE merge PATCH. It

- never creates or deletes the Secret (the Secret is shipped empty by the manifest),
- never writes an archive of zero files (an empty copy would erase the durable one),
- refuses, loudly, when the base64 value would exceed `MAX_ENCODED` bytes (nothing is truncated),
- logs one line per write (size and file count only); no file name or content is logged.

Restoring the copy into the data directory is not done here. `--once` does a single pass and exits.

The program exists twice until the deployment has switched: in Rust (`src/`, binary `cmlw-settings-sync`, one static
file in the releases) and in Python (`settings-sync/sync.py`, shipped as `bin/cmlw-settings-sync` by
`packages.<system>.cmlw`, which is what is deployed). `tests/compare.rs` runs both on the same cases.

What differs in the Rust program: it does not follow a redirect to another server (the token would go along); it keeps a file whose name is not UTF-8 (the Python program ends on one); the compressed bytes of the archive (another deflate implementation; the tar inside
is the same, so a switch writes nothing), the `User-Agent`, the text on stderr when a setting ends the program, and
the wording of the system's error messages (C library of the static build).

## mail-names Worker

`worker/mail-names.mjs` is a Cloudflare Worker for two-label mail client names, which the free edge certificate does not cover: a
Workers custom domain holds the nested name, and the Worker forwards to the single-label origin named for it in the `ORIGINS`
binding (a JSON map, host to origin host). A release carries it as `cmlw-mail-names-<version>.mjs`.

## When it looks

The sync does not poll. It watches `DATA_DIR` (and every subdirectory, including ones created later) with inotify. Events for create, modify, close-after-write, rename in or out, and delete are collected until `DEBOUNCE` seconds pass without another one (a burst of writes is one pass; a steady stream still gets a pass every 30 s). One pass is the checksum and, when it differs, the write described above. A pass also runs once at start, after the watch is in place so no change falls between the two. With no change there is no wake-up at all.

- A failed write is retried after `INTERVAL` seconds, because no new event may come.
- If inotify is not available (init fails, watch limit reached) or the watch is lost later (the data directory itself is removed or moved), it logs that once and falls back to the former loop: one pass every `INTERVAL` seconds. `--once` does one pass without a watch.

## Environment

| Variable | Default |
|---|---|
| `DATA_DIR` | `/app/data` |
| `NAME` | `bulwark-settings` (the Secret) |
| `NAMESPACE` | `mail` |
| `DEBOUNCE` | `2` (seconds of quiet after the last file event before a pass) |
| `INTERVAL` | `60` (seconds; the period of the fallback loop and of the retry after a failed write) |
| `MAX_ENCODED` | `921600` (bytes of base64) |
| `TOKEN_FILE` | `/sa/token` |
| `CA_FILE` | `/sa/ca.crt` |
| `API_URL` | `https://$KUBERNETES_SERVICE_HOST:$KUBERNETES_SERVICE_PORT` |

## Build and test

    cargo test             # unit tests and the comparison with the Python program (needs python3, tar)
    nix build .#cmlw       # the Python program
    nix flake check        # its offline unit tests

Deployed through the deployer `nixmail` (package `cmlw`).

## License

LGPL-3.0-or-later. See `COPYING.LESSER` (the LGPL) and `COPYING` (the GPL it builds on).
