# cmlw

<!-- ccid:security:begin (rendered by ccid render; do not edit by hand) -->
**Security and dependencies:** watched by Renovate (with OSV vulnerability alerts); an update is merged only when its tests pass. See the [security policy](SECURITY.md).
<!-- ccid:security:end -->

The mail web family. Today it holds one program, the Bulwark settings sync.

Bulwark (the webmail) keeps its settings as files in a data directory. The sync keeps a durable copy of that directory in one Kubernetes Secret, so the settings survive a pod restart. Every `INTERVAL` seconds it computes a checksum over the sorted file names and contents of `DATA_DIR`. When the checksum differs from the one last written (or read back from the Secret at start-up), it writes a deterministic tar.gz of the directory into key `data.tgz` of the Secret with ONE merge PATCH. It

- never creates or deletes the Secret (the Secret is shipped empty by the manifest),
- never writes an archive of zero files (an empty copy would erase the durable one),
- refuses, loudly, when the base64 value would exceed `MAX_ENCODED` bytes (nothing is truncated),
- logs one line per write (size and file count only); no file name or content is logged.

Restoring the copy into the data directory is not done here. Stdlib-only Python 3 (`settings-sync/sync.py`), shipped as `bin/cmlw-settings-sync` by `packages.<system>.cmlw`. `--once` does a single pass and exits.

## Environment

| Variable | Default |
|---|---|
| `DATA_DIR` | `/app/data` |
| `NAME` | `bulwark-settings` (the Secret) |
| `NAMESPACE` | `mail` |
| `INTERVAL` | `60` (seconds) |
| `MAX_ENCODED` | `921600` (bytes of base64) |
| `TOKEN_FILE` | `/sa/token` |
| `CA_FILE` | `/sa/ca.crt` |
| `API_URL` | `https://$KUBERNETES_SERVICE_HOST:$KUBERNETES_SERVICE_PORT` |

## Build and test

    nix build .#cmlw
    nix flake check        # runs the offline unit tests

Deployed through the deployer `nixmail` (package `cmlw`).

## License

LGPL-3.0-or-later. See `COPYING.LESSER` (the LGPL) and `COPYING` (the GPL it builds on).
