//! Runs the Python program and the Rust program on the same cases and compares requests, output and exit code.

mod common;

use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::sync::Arc;
use std::time::Duration;

use common::*;
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;

fn gunzip(blob: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    GzDecoder::new(blob).read_to_end(&mut out).unwrap();
    out
}

fn gzip(data: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    gz.write_all(data).unwrap();
    gz.finish().unwrap()
}

/// What can be seen of one run. Compressed bytes differ between deflate implementations, so archives are compared
/// as gzip header plus tar bytes, and the sizes in the log lines are checked against the archive and then removed.
#[derive(Debug, PartialEq)]
struct Seen {
    code: Option<i32>,
    stdout: Vec<String>,
    requests: Vec<(Req, Vec<u8>)>,
}

fn normalize(line: &str, patches: &[Vec<u8>]) -> String {
    if let Some(rest) = line.strip_prefix("bulwark-settings-sync: wrote ") {
        let (n, rest) = rest.split_once(' ').unwrap();
        let n: usize = n.parse().unwrap();
        assert!(patches.iter().any(|p| p.len() == n), "size in {line:?}");
        return format!("wrote N {rest}");
    }
    if let Some(rest) = line.strip_prefix("bulwark-settings-sync: REFUSED, the archive is ") {
        let (n, rest) = rest.split_once(" bytes (").unwrap();
        let (encoded, rest) = rest.split_once(' ').unwrap();
        let n: usize = n.parse().unwrap();
        assert_eq!(encoded.parse::<usize>().unwrap(), n.div_ceil(3) * 4);
        return format!("REFUSED N {rest}");
    }
    line.to_string()
}

fn seen(run: &Run, fake: &Fake) -> Seen {
    let patches = fake.patches();
    let requests = fake
        .requests()
        .into_iter()
        .map(|mut r| {
            let mut content = Vec::new();
            if r.method == "PATCH" {
                let blob = patched(&r.body);
                content = blob[..10].to_vec();
                content.extend(gunzip(&blob));
                r.body.clear();
            }
            (r, content)
        })
        .collect();
    Seen {
        code: run.code,
        stdout: run.stdout.lines().map(|l| normalize(l, &patches)).collect(),
        requests,
    }
}

struct Case {
    tmp: Tmp,
    fake: Fake,
    url: Option<String>,
    env: Vec<(&'static str, String)>,
}

fn case(fake: Fake) -> Case {
    Case {
        tmp: Tmp::new(),
        fake,
        url: None,
        env: Vec::new(),
    }
}

fn filled(fake: Fake) -> Case {
    let c = case(fake);
    c.tmp.put("a.json", b"{\"a\":1}");
    c.tmp.put("sub/b.json", b"22");
    c
}

/// Sets the case up once per implementation, runs `--once`, checks the expectation and compares the two.
#[track_caller]
fn both(name: &str, setup: impl Fn() -> Case, code: i32, lines: &[&str], patches: usize) {
    let mut reference: Option<Seen> = None;
    for which in implementations() {
        let c = setup();
        let url = c.url.clone().unwrap_or_else(|| c.fake.url.clone());
        let run = once(which, &c.tmp, &url, &c.env);
        let got = seen(&run, &c.fake);
        assert_eq!(
            run.code,
            Some(code),
            "{name} {which:?}: {} {}",
            run.stdout,
            run.stderr
        );
        assert_eq!(
            got.stdout.len(),
            lines.len(),
            "{name} {which:?}: {:#?} {}",
            got.stdout,
            run.stderr
        );
        for (line, part) in got.stdout.iter().zip(lines) {
            assert!(
                line.contains(part),
                "{name} {which:?}: {line:?} lacks {part:?}"
            );
        }
        assert_eq!(
            c.fake.patches().len(),
            patches,
            "{name} {which:?}: PATCH count"
        );
        match &reference {
            None => reference = Some(got),
            Some(want) => assert_eq!(&got, want, "{name}: {which:?} differs"),
        }
    }
}

const EMPTY: &str = "started; the Secret is empty";
const HOLDS: &str = "started; the Secret holds a copy";
const WROTE: &str = "wrote N bytes, 2 files";
const NO_FILES: &str = "holds no files; nothing written";

fn unreadable(kind: &str) -> String {
    format!("could not read the Secret ({kind}); will write on the first change")
}

fn failed(kind: &str) -> String {
    format!("write failed ({kind}); will retry")
}

#[test]
fn changes_and_nothing_to_do() {
    both("first write", || filled(Fake::new()), 0, &[EMPTY, WROTE], 1);
    both(
        "another copy stored",
        || {
            let c = filled(Fake::new());
            c.fake.store(&gzip(&[0; 1024]));
            c
        },
        0,
        &[HOLDS, WROTE],
        1,
    );
    both(
        "nothing at all",
        || case(Fake::new()),
        0,
        &[EMPTY, NO_FILES],
        0,
    );
    both(
        "emptied directory",
        || {
            let c = case(Fake::new());
            c.fake.store(&gzip(&[0; 1024]));
            c
        },
        0,
        &[HOLDS],
        0,
    );
    both(
        "missing directory",
        || {
            let mut c = case(Fake::new());
            c.env = vec![("DATA_DIR", "/nonexistent/x".into())];
            c
        },
        0,
        &[EMPTY, NO_FILES],
        0,
    );
    both(
        "names, links and sizes",
        || {
            let c = filled(Fake::new());
            c.tmp.put("z", b"");
            c.tmp.put("a-b", b"dash sorts before slash");
            c.tmp.put("a/b", &[7; 512]);
            c.tmp.put("\u{e9}t\u{e9}/\u{1F600}.json", b"not ascii");
            c.tmp.put("l".repeat(100), b"at the limit");
            c.tmp.put("m".repeat(101), b"over the limit");
            c.tmp.put(
                format!("{}/{}", "d".repeat(80), "\u{e9}".repeat(60)),
                b"both",
            );
            let noise: Vec<u8> = (0..40000u32)
                .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
                .collect();
            c.tmp.put("noise", &noise);
            symlink(c.tmp.data().join("a.json"), c.tmp.data().join("link")).unwrap();
            symlink(c.tmp.data().join("sub"), c.tmp.data().join("dirlink")).unwrap();
            std::fs::create_dir(c.tmp.data().join("hollow")).unwrap();
            c
        },
        0,
        &[EMPTY, "wrote N bytes, 10 files"],
        1,
    );
}

#[test]
fn a_second_run_is_quiet_also_across_the_two_programs() {
    for first in implementations() {
        for second in implementations() {
            let c = filled(Fake::new());
            c.tmp.put("\u{e9}", b"x");
            c.tmp.put("n".repeat(120), b"y");
            let run = once(first, &c.tmp, &c.fake.url, &[]);
            assert_eq!(run.code, Some(0), "{}", run.stderr);
            let run = once(second, &c.tmp, &c.fake.url, &[]);
            assert_eq!(run.code, Some(0), "{}", run.stderr);
            assert_eq!(
                run.stdout, "bulwark-settings-sync: started; the Secret holds a copy\n",
                "{first:?} then {second:?}"
            );
            assert_eq!(c.fake.patches().len(), 1);
        }
    }
}

/// The seed is a GNU tar made by hand: `./` names, directory members and a symlink.
#[test]
fn a_foreign_archive_of_the_same_files_is_quiet() {
    for format in ["gnu", "posix", "v7"] {
        both(
            format,
            || {
                let c = filled(Fake::new());
                let long = "k".repeat(90);
                c.tmp.put(format!("sub/{long}"), b"long");
                if format == "v7" {
                    std::fs::remove_file(c.tmp.data().join(format!("sub/{long}"))).unwrap();
                }
                let out = std::process::Command::new("tar")
                    .args(["--format", format, "-czf", "-", "-C"])
                    .arg(c.tmp.data())
                    .arg(".")
                    .output()
                    .unwrap();
                assert!(out.status.success());
                c.fake.store(&out.stdout);
                c
            },
            0,
            &[HOLDS],
            0,
        );
    }
}

#[test]
fn stored_values_that_cannot_be_read() {
    let body = |text: String| {
        move || {
            let text = text.clone();
            filled(Fake::with(move |r, _| {
                if r.method == "GET" {
                    Reply::Status(200, text.clone())
                } else {
                    Reply::Status(200, "{}".into())
                }
            }))
        }
    };
    let tar = {
        let c = filled(Fake::new());
        once(Impl::Python, &c.tmp, &c.fake.url, &[]);
        gunzip(&c.fake.patches()[0])
    };
    let whole = gzip(&tar);
    let mut flipped = whole.clone();
    for b in &mut flipped[12..32] {
        *b = 0xff;
    }
    let bad: [(&str, String, &str); 17] = [
        ("not json", "<html>".into(), "JSONDecodeError"),
        ("empty answer", String::new(), "JSONDecodeError"),
        ("cut json", "{\"data\": {".into(), "JSONDecodeError"),
        ("a list", "[1]".into(), "AttributeError"),
        ("data is text", "{\"data\": \"x\"}".into(), "AttributeError"),
        ("value is a number", secret_json("5"), "TypeError"),
        ("bad padding", secret_json("\"abc\""), "Error"),
        ("not ascii", secret_json("\"\u{e9}\""), "ValueError"),
        ("not gzip", secret_of(b"hello world"), "ReadError"),
        ("cut gzip", secret_of(&whole[..whole.len() / 2]), "EOFError"),
        ("damaged deflate", secret_of(&flipped), "ReadError"),
        ("not a tar", secret_of(&gzip(&[b'x'; 2000])), "ReadError"),
        ("gzip of nothing", secret_of(&gzip(b"")), "ReadError"),
        ("short header", secret_of(&gzip(b"abc")), "ReadError"),
        ("cut tar", secret_of(&gzip(&tar[..515])), "ReadError"),
        ("cut member", secret_of(&gzip(&tar[..512 + 3])), "ReadError"),
        ("padding only", secret_json("\"====\""), ""),
    ];
    for (name, text, kind) in bad {
        let first = unreadable(kind);
        let lines: Vec<&str> = if kind.is_empty() {
            vec![EMPTY, WROTE]
        } else {
            vec![&first, EMPTY, WROTE]
        };
        both(name, body(text), 0, &lines, 1);
    }
    for (name, text) in [
        ("no data", "{}"),
        ("data null", "{\"data\": null}"),
        ("data empty list", "{\"data\": []}"),
        ("value null", "{\"data\": {\"data.tgz\": null}}"),
        ("value empty", "{\"data\": {\"data.tgz\": \"\"}}"),
    ] {
        both(name, body(text.into()), 0, &[EMPTY, WROTE], 1);
    }
    // damage behind the end of the archive is not noticed
    let mut bad_crc = whole.clone();
    let n = bad_crc.len();
    bad_crc[n - 8..].fill(0);
    both(
        "bad checksum of the gzip",
        body(secret_of(&bad_crc)),
        0,
        &[HOLDS],
        0,
    );
    both(
        "junk between base64",
        body(secret_json(&{
            let s = secret_of(&whole);
            let v = s.split('"').nth_back(1).unwrap();
            format!("\"{}\\n {}\"", &v[..10], &v[10..])
        })),
        0,
        &[HOLDS],
        0,
    );
}

#[test]
fn refused_and_broken_requests() {
    type Make = fn() -> Reply;
    let faults: [(&str, Make, &str); 8] = [
        ("401", || Reply::Status(401, "{}".into()), "HTTPError"),
        ("404", || Reply::Status(404, "{}".into()), "HTTPError"),
        ("409", || Reply::Status(409, "{}".into()), "HTTPError"),
        ("500", || Reply::Status(500, "boom".into()), "HTTPError"),
        ("closed", || Reply::Close, "RemoteDisconnected"),
        (
            "half an answer",
            || Reply::Raw(b"HTTP/1.1 200 X\r\nContent-Length: 500\r\n\r\n{\"data\":".to_vec()),
            "IncompleteRead",
        ),
        (
            "not http",
            || Reply::Raw(b"nonsense\r\n\r\n".to_vec()),
            "BadStatusLine",
        ),
        (
            "not json",
            || Reply::Status(200, "ok".into()),
            "JSONDecodeError",
        ),
    ];
    for (name, make, kind) in faults {
        both(
            &format!("GET {name}"),
            || {
                filled(Fake::with(move |r, _| {
                    if r.method == "GET" {
                        make()
                    } else {
                        Reply::Store
                    }
                }))
            },
            0,
            &[&unreadable(kind), EMPTY, WROTE],
            1,
        );
        both(
            &format!("PATCH {name}"),
            || {
                filled(Fake::with(move |r, _| {
                    if r.method == "PATCH" {
                        make()
                    } else {
                        Reply::Store
                    }
                }))
            },
            0,
            &[EMPTY, &failed(kind)],
            1,
        );
    }
}

#[test]
fn no_answer_within_the_time_limit() {
    both(
        "GET and PATCH hang",
        || filled(Fake::with(|_, _| Reply::Hang)),
        0,
        &[&unreadable("TimeoutError"), EMPTY, &failed("TimeoutError")],
        1,
    );
}

#[test]
fn redirects() {
    both(
        "a GET is followed with the same headers",
        || {
            filled(Fake::with(|r, _| match r.path.as_str() {
                "/moved" => Reply::Store,
                _ if r.method == "GET" => Reply::Redirect(302, "/moved".into()),
                _ => Reply::Store,
            }))
        },
        0,
        &[EMPTY, WROTE],
        1,
    );
    both(
        "a GET loop ends",
        || {
            filled(Fake::with(|r, _| {
                if r.method == "GET" {
                    Reply::Redirect(307, "again".into())
                } else {
                    Reply::Store
                }
            }))
        },
        0,
        &[&unreadable("HTTPError"), EMPTY, WROTE],
        1,
    );
    both(
        "a PATCH is not followed",
        || {
            filled(Fake::with(|r, _| {
                if r.method == "PATCH" {
                    Reply::Redirect(307, "/moved".into())
                } else {
                    Reply::Store
                }
            }))
        },
        0,
        &[EMPTY, &failed("HTTPError")],
        1,
    );
}

#[test]
fn server_away_and_bad_addresses() {
    for (url, kind) in [
        ("http://127.0.0.1:1", "URLError"),
        ("http://nowhere.invalid:80", "URLError"),
        ("127.0.0.1", "ValueError"),
        ("gopher://127.0.0.1", "URLError"),
        ("http://127.0.0.1:x", "InvalidURL"),
    ] {
        both(
            url,
            || {
                let mut c = filled(Fake::new());
                c.url = Some(url.into());
                c
            },
            0,
            &[&unreadable(kind), EMPTY, &failed(kind)],
            0,
        );
    }
}

#[test]
fn token_and_names() {
    both(
        "no token",
        || {
            let mut c = filled(Fake::new());
            c.env = vec![("TOKEN_FILE", "/nonexistent/token".into())];
            c
        },
        0,
        &[
            &unreadable("FileNotFoundError"),
            EMPTY,
            &failed("FileNotFoundError"),
        ],
        0,
    );
    both(
        "token with blanks, other names",
        || {
            let mut c = filled(Fake::new());
            std::fs::write(c.tmp.0.join("token"), "  abc.def \n\n").unwrap();
            c.env = vec![("NAMESPACE", "other".into()), ("NAME", "thing".into())];
            c
        },
        0,
        &[EMPTY, WROTE],
        1,
    );
}

#[test]
fn settings_that_end_the_program() {
    for (key, value) in [
        ("INTERVAL", "often"),
        ("DEBOUNCE", ""),
        ("MAX_ENCODED", "1.5"),
    ] {
        both(
            key,
            || {
                let mut c = filled(Fake::new());
                c.env = vec![(key, value.into())];
                c
            },
            1,
            &[],
            0,
        );
    }
    both(
        "https without the CA file",
        || {
            let mut c = filled(Fake::new());
            c.url = Some("https://127.0.0.1:1".into());
            c.env = vec![("CA_FILE", "/nonexistent/ca".into())];
            c
        },
        1,
        &[],
        0,
    );
}

#[test]
fn size_limit() {
    both(
        "far over",
        || {
            let mut c = filled(Fake::new());
            c.env = vec![("MAX_ENCODED", " 1_0 ".into())];
            c
        },
        0,
        &[
            EMPTY,
            "REFUSED N base64) over the 10 limit; the Secret is unchanged and settings are NOT durable",
        ],
        0,
    );
    // the exact boundary, with each program's own compressed size
    for which in implementations() {
        let c = filled(Fake::new());
        once(which, &c.tmp, &c.fake.url, &[]);
        let encoded = c.fake.patches()[0].len().div_ceil(3) * 4;
        for (limit, patches) in [(encoded, 1), (encoded - 1, 0)] {
            let c = filled(Fake::new());
            let run = once(
                which,
                &c.tmp,
                &c.fake.url,
                &[("MAX_ENCODED", limit.to_string())],
            );
            assert_eq!(c.fake.patches().len(), patches, "{which:?} {}", run.stdout);
        }
    }
}

#[test]
fn unreadable_entries() {
    both(
        "a file that cannot be read",
        || {
            let c = filled(Fake::new());
            std::fs::set_permissions(
                c.tmp.data().join("a.json"),
                PermissionsExt::from_mode(0o000),
            )
            .unwrap();
            c
        },
        0,
        &[
            EMPTY,
            "could not read the data directory (PermissionError); will retry",
        ],
        0,
    );
}

/// The Python program ends on such a name, at every start. On tmpfs: a ZFS dataset may refuse the name.
#[test]
fn fault_a_name_that_is_not_utf8() {
    let name = std::ffi::OsStr::from_bytes(b"bad\xff");
    for (which, code) in [(Impl::Python, 1), (Impl::Rust, 0)] {
        let c = Tmp::below(std::path::Path::new("/dev/shm"));
        c.put(name, b"x");
        let fake = Fake::new();
        let run = once(which, &c, &fake.url, &[]);
        assert_eq!(run.code, Some(code), "{which:?}: {}", run.stderr);
        assert_eq!(fake.patches().len(), usize::from(code == 0), "{which:?}");
        if which == Impl::Rust {
            // the copy restores with tar, and reading it back finds it unchanged
            let out = c.0.join("out");
            std::fs::create_dir(&out).unwrap();
            std::fs::write(c.0.join("data.tgz"), &fake.patches()[0]).unwrap();
            let tar = std::process::Command::new("tar")
                .arg("-xzf")
                .arg(c.0.join("data.tgz"))
                .arg("-C")
                .arg(&out)
                .output()
                .unwrap();
            assert!(
                tar.status.success(),
                "{}",
                String::from_utf8_lossy(&tar.stderr)
            );
            assert_eq!(std::fs::read(out.join(name)).unwrap(), b"x");
            let again = once(which, &c, &fake.url, &[]);
            assert_eq!(
                again.stdout,
                "bulwark-settings-sync: started; the Secret holds a copy\n"
            );
        }
    }
}

// ---- TLS ------------------------------------------------------------------------------------------------------

fn pki() -> (String, Arc<rustls::ServerConfig>) {
    use rcgen::*;
    let ca_key = KeyPair::generate().unwrap();
    let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    ca.distinguished_name.push(DnType::CommonName, "test CA");
    let ca_pem = ca.self_signed(&ca_key).unwrap().pem();
    let issuer = Issuer::new(ca, ca_key);
    let key = KeyPair::generate().unwrap();
    let mut leaf = CertificateParams::new(vec!["127.0.0.1".into(), "::1".into()]).unwrap();
    leaf.use_authority_key_identifier_extension = true;
    leaf.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let cert = leaf.signed_by(&key, &issuer).unwrap();
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        #[allow(deprecated)]
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![cert.der().clone()],
        rustls::pki_types::PrivateKeyDer::try_from(key.serialize_der()).unwrap(),
    )
    .unwrap();
    (ca_pem, Arc::new(config))
}

#[test]
fn https_with_the_cluster_ca_and_the_default_address() {
    let (ca, config) = pki();
    let (other_ca, _) = pki();
    for host in ["127.0.0.1", "::1"] {
        both(
            host,
            || {
                let mut c = filled(Fake::start(
                    host,
                    Some(config.clone()),
                    Arc::new(|_, _| Reply::Store),
                ));
                std::fs::write(c.tmp.0.join("ca.crt"), &ca).unwrap();
                c.url = Some(String::new());
                c.env = vec![
                    ("CA_FILE", c.tmp.0.join("ca.crt").to_str().unwrap().into()),
                    ("KUBERNETES_SERVICE_HOST", host.into()),
                    ("KUBERNETES_SERVICE_PORT", c.fake.port.to_string()),
                ];
                c
            },
            0,
            &[EMPTY, WROTE],
            1,
        );
    }
    for (name, ca_file) in [
        ("a foreign CA", other_ca.as_str()),
        ("only the system CAs", ""),
    ] {
        both(
            name,
            || {
                let mut c = filled(Fake::start(
                    "127.0.0.1",
                    Some(config.clone()),
                    Arc::new(|_, _| Reply::Store),
                ));
                if !ca_file.is_empty() {
                    std::fs::write(c.tmp.0.join("ca.crt"), ca_file).unwrap();
                    c.env = vec![("CA_FILE", c.tmp.0.join("ca.crt").to_str().unwrap().into())];
                }
                c
            },
            0,
            &[&unreadable("URLError"), EMPTY, &failed("URLError")],
            0,
        );
    }
}

// ---- left running ---------------------------------------------------------------------------------------------

/// Runs a scenario with both programs and compares their lines and requests.
fn both_running(scenario: impl Fn(Impl) -> (Vec<String>, Fake)) {
    let mut reference: Option<(Vec<String>, Seen)> = None;
    for which in implementations() {
        let (lines, fake) = scenario(which);
        let run = Run {
            code: None,
            stdout: lines.join("\n"),
            stderr: String::new(),
        };
        let got = seen(&run, &fake);
        match &reference {
            None => reference = Some((lines, got)),
            Some((_, want)) => assert_eq!(&got, want, "{which:?} differs"),
        }
    }
}

fn quick() -> Vec<(&'static str, String)> {
    vec![("DEBOUNCE", "0.5".into()), ("INTERVAL", "1".into())]
}

const PAUSE: Duration = Duration::from_millis(1500);

#[test]
fn watching() {
    both_running(|which| {
        let c = filled(Fake::new());
        let mut p = Running::start(which, &c.tmp, &c.fake.url, &quick());
        p.expect("watching the data directory for changes (inotify, 0.5 s debounce)");
        p.expect("wrote");
        p.quiet(PAUSE);
        for i in 0..10 {
            c.tmp.put("a.json", format!("v{i}").as_bytes());
            std::thread::sleep(Duration::from_millis(30));
        }
        p.expect("wrote");
        p.quiet(PAUSE);
        std::fs::create_dir_all(c.tmp.data().join("deep/er")).unwrap();
        p.quiet(PAUSE); // empty directories change no file
        c.tmp.put("deep/er/c", b"1");
        p.expect("wrote");
        std::fs::rename(c.tmp.data().join("a.json"), c.tmp.data().join("sub/a")).unwrap();
        p.expect("wrote");
        std::fs::create_dir_all(c.tmp.0.join("other/inner")).unwrap();
        std::fs::rename(c.tmp.0.join("other"), c.tmp.data().join("other")).unwrap();
        p.quiet(PAUSE);
        c.tmp.put("other/inner/f", b"1");
        p.expect("wrote");
        std::fs::remove_file(c.tmp.data().join("sub/a")).unwrap();
        p.expect("wrote");
        std::fs::rename(c.tmp.data(), c.tmp.0.join("gone")).unwrap();
        p.expect("the watch failed (WatchLost: the data directory was removed or moved); checking every 1 s instead");
        p.expect("holds no files");
        std::fs::rename(c.tmp.0.join("gone"), c.tmp.data()).unwrap();
        c.tmp.put("back", b"1");
        p.expect("wrote");
        let lines = p
            .seen
            .iter()
            .filter(|l| !l.contains("holds no files"))
            .cloned()
            .collect();
        (lines, c.fake)
    });
}

#[test]
fn removing_the_directory_ends_the_watch() {
    both_running(|which| {
        let c = case(Fake::new());
        let mut p = Running::start(which, &c.tmp, &c.fake.url, &quick());
        p.expect("watching");
        p.expect("holds no files");
        std::fs::remove_dir(c.tmp.data()).unwrap();
        p.expect("the watch failed (WatchLost: ");
        p.expect("holds no files");
        let lines = p.seen.iter().take(4).cloned().collect();
        (lines, c.fake)
    });
}

#[test]
fn without_a_watch_it_looks_at_intervals() {
    both_running(|which| {
        let c = case(Fake::new());
        std::fs::remove_dir(c.tmp.data()).unwrap();
        let mut p = Running::start(which, &c.tmp, &c.fake.url, &quick());
        p.expect("inotify is not available (FileNotFoundError: [Errno 2] inotify_add_watch: No such file or directory); checking every 1 s instead");
        p.expect("holds no files");
        c.tmp.put("a", b"1");
        p.expect("wrote");
        p.quiet(Duration::from_millis(2500));
        c.tmp.put("a", b"2");
        p.expect("wrote");
        let lines = p
            .seen
            .iter()
            .filter(|l| !l.contains("holds no files"))
            .cloned()
            .collect();
        (lines, c.fake)
    });
}

#[test]
fn a_failed_write_is_tried_again_without_an_event() {
    both_running(|which| {
        let c = filled(Fake::with(|r, n| {
            if r.method == "PATCH" && n < 3 {
                Reply::Status(500, "{}".into())
            } else {
                Reply::Store
            }
        }));
        let mut p = Running::start(which, &c.tmp, &c.fake.url, &quick());
        p.expect("write failed (HTTPError)");
        p.expect("write failed (HTTPError)");
        p.expect("wrote");
        p.quiet(Duration::from_millis(2500));
        (p.seen.clone(), c.fake)
    });
}

/// The write arrived but its answer did not, and the directory is back at its earlier state before the retry. The
/// Python program takes the earlier copy for durable then and leaves the other one in the Secret.
#[test]
fn a_write_without_an_answer_may_have_arrived() {
    let c = filled(Fake::with(|_, n| {
        if n == 2 {
            Reply::StoreAndClose
        } else {
            Reply::Store
        }
    }));
    let mut p = Running::start(Impl::Rust, &c.tmp, &c.fake.url, &quick());
    p.expect("wrote");
    c.tmp.put("a.json", b"changed");
    p.expect("write failed");
    c.tmp.put("a.json", b"{\"a\":1}");
    p.expect("wrote");
    let patches = c.fake.patches();
    assert_eq!(patches.first(), patches.last());
}

#[test]
fn a_file_that_cannot_be_read_is_tried_again() {
    both_running(|which| {
        let c = filled(Fake::new());
        std::fs::set_permissions(
            c.tmp.data().join("a.json"),
            PermissionsExt::from_mode(0o000),
        )
        .unwrap();
        let mut p = Running::start(which, &c.tmp, &c.fake.url, &quick());
        p.expect("could not read the data directory (PermissionError)");
        std::fs::set_permissions(
            c.tmp.data().join("a.json"),
            PermissionsExt::from_mode(0o600),
        )
        .unwrap();
        p.expect("wrote");
        let lines = p
            .seen
            .iter()
            .filter(|l| !l.contains("could not read"))
            .cloned()
            .collect();
        (lines, c.fake)
    });
}

// ---- faults of the Python program, ported as they are ---------------------------------------------------------

/// The Python program passes over a directory it cannot list, and the partial copy replaces the durable one.
#[test]
fn fault_a_directory_that_cannot_be_listed_is_left_out() {
    for (which, line, patches) in [
        (Impl::Python, "wrote ", 1),
        (
            Impl::Rust,
            "could not read the data directory (PermissionError); will retry",
            0,
        ),
    ] {
        let c = filled(Fake::new());
        std::fs::set_permissions(c.tmp.data().join("sub"), PermissionsExt::from_mode(0o000))
            .unwrap();
        let run = once(which, &c.tmp, &c.fake.url, &[]);
        std::fs::set_permissions(c.tmp.data().join("sub"), PermissionsExt::from_mode(0o700))
            .unwrap();
        assert!(run.stdout.contains(line), "{which:?}: {}", run.stdout);
        assert_eq!(c.fake.patches().len(), patches, "{which:?}");
    }
}

/// The Python program sends the bearer token along when a GET is redirected to another server.
#[test]
fn fault_the_token_follows_a_redirect_to_another_server() {
    for (which, asked) in [(Impl::Python, 1), (Impl::Rust, 0)] {
        let elsewhere = Fake::new();
        let to = format!("{}/x", elsewhere.url);
        let c = filled(Fake::with(move |r, _| {
            if r.method == "GET" {
                Reply::Redirect(302, to.clone())
            } else {
                Reply::Store
            }
        }));
        let run = once(which, &c.tmp, &c.fake.url, &[]);
        assert_eq!(
            elsewhere.requests().len(),
            asked,
            "{which:?}: {}",
            run.stdout
        );
        if which == Impl::Python {
            assert_eq!(elsewhere.requests()[0].authorization, "Bearer tkn");
        } else {
            assert!(
                run.stdout.contains(&unreadable("HTTPError")),
                "{}",
                run.stdout
            );
        }
    }
}

/// A subdirectory that is gone again before it can be watched ends the watch for good, and events that never pause
/// keep the pass from running at all. Neither can be timed from outside, so the functions are called directly.
#[test]
fn fault_the_watch_of_the_python_program() {
    let script = r#"
import sys, importlib.util
spec = importlib.util.spec_from_file_location("sync", sys.argv[1])
sync = importlib.util.module_from_spec(spec)
spec.loader.exec_module(sync)
w = sync.Watcher(sys.argv[2])
try:
    w._add_tree(sys.argv[2] + "/gone-again")
except FileNotFoundError:
    print("gone subdirectory raises")

class Stream:
    now = 0.0
    def wait(self, timeout):
        self.now += 1.0
        return None if self.now > 100 else True

passes = []
s = Stream()
sync.watch_loop(s, lambda: passes.append(s.now) or True, 2.0, 60.0, 30.0, clock=lambda: s.now)
print("passes", len(passes))
"#;
    let tmp = Tmp::new();
    let out = std::process::Command::new("python3")
        .args(["-B", "-c", script])
        .arg(python_script())
        .arg(tmp.data())
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "gone subdirectory raises\npasses 1\n",
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
