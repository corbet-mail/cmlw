//! The checksum and the archive of the data directory.

use std::fmt::Write as _;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use flate2::read::MultiGzDecoder;
use flate2::{Compression, GzBuilder};
use sha2::{Digest, Sha256};

const BLOCK: usize = 512;
const RECORD: usize = 20 * BLOCK;

pub struct Snapshot {
    pub digest: String,
    pub blob: Vec<u8>,
    pub count: usize,
}

pub enum SnapshotError {
    /// A file could not be read; the text is the name of the Python exception. A later pass may succeed.
    Read(&'static str),
    /// The pass cannot work at all; this ends the program.
    Fatal(String),
}

/// The Python name of an `OSError`.
pub fn os_error_name(e: &io::Error) -> &'static str {
    use io::ErrorKind as K;
    match e.kind() {
        K::NotFound => "FileNotFoundError",
        K::PermissionDenied => "PermissionError",
        K::NotADirectory => "NotADirectoryError",
        K::IsADirectory => "IsADirectoryError",
        _ => "OSError",
    }
}

/// Every regular file below `dir`, relative to the top. A directory that cannot be listed fails the walk: a partial
/// copy must never replace the durable one.
fn walk(dir: &Path, rel: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let rel = rel.join(entry.file_name());
        if kind.is_dir() {
            walk(&entry.path(), &rel, out)?;
        } else if kind.is_file() {
            out.push(rel);
        }
    }
    Ok(())
}

fn files_of(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    match walk(root, Path::new(""), &mut out) {
        // no data directory holds no files
        Err(e) if e.kind() == io::ErrorKind::NotFound && !root.exists() => {}
        done => done?,
    }
    out.sort_by(|a, b| a.as_os_str().as_bytes().cmp(b.as_os_str().as_bytes()));
    Ok(out)
}

fn hex(digest: impl AsRef<[u8]>) -> String {
    digest.as_ref().iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

fn add_to_checksum(h: &mut Sha256, name: &[u8], data: &[u8]) {
    h.update(name);
    h.update([0]);
    h.update(Sha256::digest(data));
}

/// Checksum, tar.gz and file count of the directory. The archive is deterministic (no times, sorted).
pub fn snapshot(root: &Path) -> Result<Snapshot, SnapshotError> {
    let names = files_of(root).map_err(|e| SnapshotError::Read(os_error_name(&e)))?;
    let mut h = Sha256::new();
    let mut tar = Vec::new();
    for rel in &names {
        let data =
            std::fs::read(root.join(rel)).map_err(|e| SnapshotError::Read(os_error_name(&e)))?;
        let name = rel.as_os_str().as_bytes();
        add_to_checksum(&mut h, name, &data);
        add_member(&mut tar, name, &data);
    }
    // two empty blocks end the archive, then it is padded to a whole record
    tar.resize(tar.len() + 2 * BLOCK, 0);
    tar.resize(tar.len().next_multiple_of(RECORD), 0);
    let mut gz = GzBuilder::new()
        .mtime(0)
        .operating_system(255)
        .write(Vec::new(), Compression::best());
    let blob = io::Write::write_all(&mut gz, &tar)
        .and_then(|()| gz.finish())
        .map_err(|e| SnapshotError::Fatal(format!("could not compress the archive: {e}")))?;
    Ok(Snapshot {
        digest: hex(h.finalize()),
        blob,
        count: names.len(),
    })
}

fn pad(tar: &mut Vec<u8>) {
    tar.resize(tar.len().next_multiple_of(BLOCK), 0);
}

/// One member in POSIX pax format, byte for byte as Python's `tarfile` writes it.
fn add_member(tar: &mut Vec<u8>, name: &[u8], data: &[u8]) {
    let mut records = Vec::new();
    if std::str::from_utf8(name).is_err() {
        // says that the path record below is raw bytes
        records.extend(pax_record("hdrcharset", b"BINARY"));
    }
    if !name.is_ascii() || name.len() > 100 {
        records.extend(pax_record("path", name));
    }
    let mut size = data.len() as u64;
    if size >= 1 << 33 {
        records.extend(pax_record("size", size.to_string().as_bytes()));
        size = 0;
    }
    if !records.is_empty() {
        header(tar, b"././@PaxHeader", 0, records.len() as u64, b'x');
        tar.extend_from_slice(&records);
        pad(tar);
    }
    // for readers without pax: one '?' for each character or stray byte outside ASCII
    let mut short = Vec::new();
    for chunk in name.utf8_chunks() {
        short.extend(
            chunk
                .valid()
                .chars()
                .map(|c| if c.is_ascii() { c as u8 } else { b'?' }),
        );
        short.extend(chunk.invalid().iter().map(|_| b'?'));
    }
    header(tar, &short, 0o600, size, b'0');
    tar.extend_from_slice(data);
    pad(tar);
}

/// `"<length> <key>=<value>\n"`, where the length counts its own digits.
fn pax_record(key: &str, value: &[u8]) -> Vec<u8> {
    let base = key.len() + value.len() + 3;
    let mut len = 0;
    loop {
        let next = base + len.to_string().len();
        if next == len {
            break;
        }
        len = next;
    }
    let mut out = format!("{len} {key}=").into_bytes();
    out.extend_from_slice(value);
    out.push(b'\n');
    out
}

fn header(tar: &mut Vec<u8>, name: &[u8], mode: u32, size: u64, kind: u8) {
    let mut h = [0u8; BLOCK];
    let name = &name[..name.len().min(100)];
    h[..name.len()].copy_from_slice(name);
    let mut put = |at: usize, text: String| h[at..at + text.len()].copy_from_slice(text.as_bytes());
    put(100, format!("{mode:07o}")); // mode
    put(108, format!("{:07o}", 0)); // uid
    put(116, format!("{:07o}", 0)); // gid
    put(124, format!("{size:011o}"));
    put(136, format!("{:011o}", 0)); // mtime
    put(148, "        ".into()); // checksum while it is computed
    put(257, "ustar\u{0}00".into());
    h[156] = kind;
    let sum: u32 = h.iter().map(|&b| u32::from(b)).sum();
    h[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
    tar.extend_from_slice(&h);
}

/// Python's `os.path.normpath`, on bytes.
fn normpath(path: &[u8]) -> Vec<u8> {
    let slashes = path.iter().take_while(|&&c| c == b'/').count();
    let prefix: &[u8] = match slashes {
        0 => b"",
        2 => b"//",
        _ => b"/",
    };
    let mut parts: Vec<&[u8]> = Vec::new();
    for part in path.split(|&c| c == b'/') {
        match part {
            b"" | b"." => {}
            b".." if parts.last().is_some_and(|&p| p != b"..") => {
                parts.pop();
            }
            b".." if slashes > 0 => {}
            _ => parts.push(part),
        }
    }
    let mut out = prefix.to_vec();
    out.extend(parts.join(&b'/'));
    if out.is_empty() { b".".to_vec() } else { out }
}

/// Checksum, as [`snapshot`] defines it, of a stored tar.gz. The error is the name of the Python exception.
pub fn checksum_of_archive(blob: &[u8]) -> Result<String, &'static str> {
    let mut raw = Vec::new();
    // an error behind the end of the archive does not matter, so it is looked at only if the reading fails
    let broken = MultiGzDecoder::new(blob).read_to_end(&mut raw).err();
    let failure = match &broken {
        Some(e) if e.kind() == io::ErrorKind::UnexpectedEof => "EOFError",
        _ => "ReadError",
    };
    if raw.len() < BLOCK {
        return Err(failure);
    }
    let mut items = Vec::new();
    let mut archive = tar::Archive::new(raw.as_slice());
    for entry in archive.entries().map_err(|_| failure)? {
        let mut entry = entry.map_err(|_| failure)?;
        let kind = entry.header().entry_type();
        let name = entry.path_bytes().into_owned();
        let old_style_dir = entry.header().as_bytes()[156] == 0 && name.ends_with(b"/");
        if !(kind.is_file() || kind.is_contiguous() || kind.is_gnu_sparse()) || old_style_dir {
            continue;
        }
        let size = entry.size();
        let mut data = Vec::new();
        entry.read_to_end(&mut data).map_err(|_| failure)?;
        if data.len() as u64 != size {
            return Err(failure);
        }
        items.push((normpath(&name), data));
    }
    items.sort();
    let mut h = Sha256::new();
    for (name, data) in items {
        add_to_checksum(&mut h, &name, &data);
    }
    Ok(hex(h.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normpath_as_python() {
        for (from, to) in [
            ("./a", "a"),
            ("a//b/./c/", "a/b/c"),
            ("a/../b", "b"),
            ("../a", "../a"),
            ("/../a", "/a"),
            ("//a", "//a"),
            ("///a", "/a"),
            ("./", "."),
        ] {
            assert_eq!(normpath(from.as_bytes()), to.as_bytes());
        }
    }

    #[test]
    fn pax_record_length_counts_itself() {
        assert_eq!(pax_record("path", b"ab"), b"11 path=ab\n");
        let long = vec![b'n'; 92];
        assert_eq!(pax_record("path", &long).len(), 102);
    }
}
