//! One pass: compare the directory with what is durable and write the Secret when they differ.

use std::path::Path;

use crate::api::Api;
use crate::log;
use crate::snapshot::{Snapshot, SnapshotError, snapshot};

pub struct Syncer<'a> {
    pub api: &'a Api,
    pub root: &'a Path,
    pub max_encoded: i128,
    /// Checksum of the copy that is durable now.
    pub last: Option<String>,
}

impl Syncer<'_> {
    /// `Ok(false)` when the pass has to be run again. `Err` ends the program.
    pub fn do_pass(&mut self) -> Result<bool, String> {
        let snap = match snapshot(self.root) {
            Ok(snap) => snap,
            // a file vanished while it was read; its own event or the retry runs the next pass
            Err(SnapshotError::Read(kind)) => {
                log(&format!(
                    "bulwark-settings-sync: could not read the data directory ({kind}); will retry"
                ));
                return Ok(false);
            }
            Err(SnapshotError::Fatal(msg)) => return Err(msg),
        };
        Ok(self.store(snap))
    }

    /// `false` only when a write failed and should be retried.
    fn store(&mut self, snap: Snapshot) -> bool {
        let Snapshot {
            digest,
            blob,
            count,
        } = snap;
        if self.last.as_ref() == Some(&digest) {
            return true;
        }
        if count == 0 {
            log(
                "bulwark-settings-sync: the data directory holds no files; nothing written (an empty copy would erase the durable one)",
            );
            return true;
        }
        let encoded = blob.len().div_ceil(3) * 4;
        if encoded as i128 > self.max_encoded {
            log(&format!(
                "bulwark-settings-sync: REFUSED, the archive is {} bytes ({encoded} base64) over the {} limit; the Secret is unchanged and settings are NOT durable until this is fixed",
                blob.len(),
                self.max_encoded
            ));
            return true;
        }
        if let Err(e) = self.api.write(&blob) {
            log(&format!(
                "bulwark-settings-sync: write failed ({}); will retry",
                e.0
            ));
            // the write may have arrived although its answer did not: what is durable is unknown now
            self.last = None;
            return false;
        }
        log(&format!(
            "bulwark-settings-sync: wrote {} bytes, {count} files",
            blob.len()
        ));
        self.last = Some(digest);
        true
    }
}
