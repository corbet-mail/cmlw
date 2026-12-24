//! A fake Kubernetes API on loopback and a runner for both implementations of the settings sync.

#![allow(dead_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

pub const WAIT: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Impl {
    Python,
    Rust,
}

pub fn python_script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("settings-sync/sync.py")
}

pub fn implementations() -> Vec<Impl> {
    vec![Impl::Python, Impl::Rust]
}

impl Impl {
    pub fn command(self) -> Command {
        match self {
            Impl::Python => {
                let mut c = Command::new("python3");
                c.arg("-B").arg(python_script());
                c
            }
            Impl::Rust => Command::new(env!("CARGO_BIN_EXE_cmlw-settings-sync")),
        }
    }
}

// ---- directories ----------------------------------------------------------------------------------------------

pub struct Tmp(pub PathBuf);

impl Tmp {
    pub fn new() -> Tmp {
        Tmp::below(Path::new(env!("CARGO_TARGET_TMPDIR")))
    }
    pub fn below(dir: &Path) -> Tmp {
        static N: AtomicUsize = AtomicUsize::new(0);
        let p = dir.join(format!(
            "cmlw-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(p.join("data")).unwrap();
        std::fs::write(p.join("token"), "tkn\n").unwrap();
        Tmp(p)
    }
    pub fn data(&self) -> PathBuf {
        self.0.join("data")
    }
    /// A path below this folder that does not exist. (A fixed name such as /nonexistent does exist on some machines, locked.)
    pub fn missing(&self, name: &str) -> String {
        self.0.join("missing").join(name).display().to_string()
    }
    pub fn put(&self, name: impl AsRef<Path>, content: &[u8]) {
        let p = self.data().join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// ---- the fake API ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct Req {
    pub method: String,
    pub path: String,
    pub authorization: String,
    pub accept: String,
    pub content_type: String,
    pub body: Vec<u8>,
}

pub enum Reply {
    /// Status and body.
    Status(u16, String),
    Redirect(u16, String),
    /// Bytes as they are, then the connection is closed.
    Raw(Vec<u8>),
    Close,
    /// No answer until the client gives up.
    Hang,
    /// What a Secret store would answer.
    Store,
    /// Stored, but the answer is lost.
    StoreAndClose,
}

type Script = dyn Fn(&Req, usize) -> Reply + Send + Sync;

pub struct Fake {
    pub url: String,
    pub port: u16,
    pub requests: Arc<Mutex<Vec<Req>>>,
    pub stored: Arc<Mutex<Option<Vec<u8>>>>,
}

fn listener(host: &str) -> TcpListener {
    static NEXT: AtomicU16 = AtomicU16::new(0);
    let base = 20000 + (std::process::id() % 100) as u16 * 100;
    loop {
        let port = base + NEXT.fetch_add(1, Ordering::SeqCst);
        if let Ok(l) = TcpListener::bind((host, port)) {
            return l;
        }
    }
}

trait Conn: Read + Write {}
impl<T: Read + Write> Conn for T {}

impl Fake {
    pub fn new() -> Fake {
        Fake::with(|_, _| Reply::Store)
    }

    pub fn with(script: impl Fn(&Req, usize) -> Reply + Send + Sync + 'static) -> Fake {
        Fake::start("127.0.0.1", None, Arc::new(script))
    }

    pub fn start(host: &str, tls: Option<Arc<rustls::ServerConfig>>, script: Arc<Script>) -> Fake {
        let l = listener(host);
        let port = l.local_addr().unwrap().port();
        let scheme = if tls.is_some() { "https" } else { "http" };
        let shown = if host.contains(':') {
            format!("[{host}]")
        } else {
            host.to_string()
        };
        let fake = Fake {
            url: format!("{scheme}://{shown}:{port}"),
            port,
            requests: Arc::default(),
            stored: Arc::default(),
        };
        let (requests, stored) = (fake.requests.clone(), fake.stored.clone());
        std::thread::spawn(move || {
            for stream in l.incoming() {
                let Ok(stream) = stream else { continue };
                let (script, requests, stored, tls) = (
                    script.clone(),
                    requests.clone(),
                    stored.clone(),
                    tls.clone(),
                );
                std::thread::spawn(move || serve(stream, tls, &*script, &requests, &stored));
            }
        });
        fake
    }

    pub fn store(&self, blob: &[u8]) {
        *self.stored.lock().unwrap() = Some(blob.to_vec());
    }

    pub fn requests(&self) -> Vec<Req> {
        self.requests.lock().unwrap().clone()
    }

    /// The archives of every PATCH received.
    pub fn patches(&self) -> Vec<Vec<u8>> {
        self.requests()
            .iter()
            .filter(|r| r.method == "PATCH")
            .map(|r| patched(&r.body))
            .collect()
    }
}

pub fn patched(body: &[u8]) -> Vec<u8> {
    let text = std::str::from_utf8(body).unwrap();
    let b64 = text
        .strip_prefix("{\"data\": {\"data.tgz\": \"")
        .and_then(|t| t.strip_suffix("\"}}"))
        .unwrap_or_else(|| panic!("unexpected PATCH body"));
    STANDARD.decode(b64).unwrap()
}

pub fn secret_json(value: &str) -> String {
    format!("{{\"kind\": \"Secret\", \"data\": {{\"data.tgz\": {value}}}}}")
}

pub fn secret_of(blob: &[u8]) -> String {
    secret_json(&format!("\"{}\"", STANDARD.encode(blob)))
}

fn serve(
    stream: TcpStream,
    tls: Option<Arc<rustls::ServerConfig>>,
    script: &Script,
    requests: &Mutex<Vec<Req>>,
    stored: &Mutex<Option<Vec<u8>>>,
) {
    let stream: Box<dyn Conn> = match tls {
        Some(config) => {
            let Ok(conn) = rustls::ServerConnection::new(config) else {
                return;
            };
            Box::new(rustls::StreamOwned::new(conn, stream))
        }
        None => Box::new(stream),
    };
    let mut r = BufReader::new(stream);
    let mut line = String::new();
    if r.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = line.split(' ');
    let mut req = Req {
        method: parts.next().unwrap_or("").into(),
        path: parts.next().unwrap_or("").into(),
        authorization: String::new(),
        accept: String::new(),
        content_type: String::new(),
        body: Vec::new(),
    };
    let mut length = 0;
    loop {
        let mut h = String::new();
        if r.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
            break;
        }
        let Some((k, v)) = h.split_once(':') else {
            continue;
        };
        let v = v.trim().to_string();
        match k.to_ascii_lowercase().as_str() {
            "authorization" => req.authorization = v,
            "accept" => req.accept = v,
            "content-type" => req.content_type = v,
            "content-length" => length = v.parse().unwrap_or(0),
            _ => {}
        }
    }
    req.body = vec![0; length];
    if r.read_exact(&mut req.body).is_err() {
        return;
    }
    let n = {
        let mut all = requests.lock().unwrap();
        all.push(req.clone());
        all.len() - 1
    };
    let mut w = r.into_inner();
    let send = |w: &mut Box<dyn Conn>, status: u16, extra: &str, body: &str| {
        let _ = write!(
            w,
            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = w.flush();
    };
    match script(&req, n) {
        Reply::Status(status, body) => send(&mut w, status, "", &body),
        Reply::Redirect(status, to) => send(&mut w, status, &format!("Location: {to}\r\n"), ""),
        Reply::Raw(bytes) => {
            let _ = w.write_all(&bytes);
            let _ = w.flush();
        }
        Reply::Close => {}
        Reply::StoreAndClose => *stored.lock().unwrap() = Some(patched(&req.body)),
        Reply::Hang => {
            let _ = w.read(&mut [0; 1]);
        }
        Reply::Store => {
            let mut stored = stored.lock().unwrap();
            if req.method == "PATCH" {
                *stored = Some(patched(&req.body));
            }
            let body = match &*stored {
                Some(blob) => secret_of(blob),
                None => "{\"kind\": \"Secret\"}".into(),
            };
            send(&mut w, 200, "", &body);
        }
    }
}

// ---- running the programs -------------------------------------------------------------------------------------

pub fn command(which: Impl, tmp: &Tmp, url: &str, env: &[(&str, String)]) -> Command {
    let mut c = which.command();
    c.env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("DATA_DIR", tmp.data())
        .env("TOKEN_FILE", tmp.0.join("token"))
        .env("CA_FILE", "")
        .env("API_URL", url)
        .current_dir(&tmp.0);
    for (k, v) in env {
        c.env(k, v);
    }
    c.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    c
}

pub struct Run {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

pub fn once(which: Impl, tmp: &Tmp, url: &str, env: &[(&str, String)]) -> Run {
    let child = command(which, tmp, url, env).arg("--once").spawn().unwrap();
    let pid = child.id();
    let (tx, rx) = channel();
    std::thread::spawn(move || tx.send(child.wait_with_output()));
    let out = rx.recv_timeout(WAIT).unwrap_or_else(|_| {
        let _ = Command::new("kill").arg(pid.to_string()).status();
        panic!("{which:?} did not end")
    });
    let out = out.unwrap();
    Run {
        code: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

/// A program left running; its output lines arrive on a channel.
pub struct Running {
    child: Child,
    lines: Receiver<String>,
    pub seen: Vec<String>,
}

impl Running {
    pub fn start(which: Impl, tmp: &Tmp, url: &str, env: &[(&str, String)]) -> Running {
        let mut child = command(which, tmp, url, env).spawn().unwrap();
        let out = child.stdout.take().unwrap();
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Running {
            child,
            lines,
            seen: Vec::new(),
        }
    }

    /// Waits for the next line that holds `part`.
    pub fn expect(&mut self, part: &str) {
        loop {
            let line = self
                .lines
                .recv_timeout(WAIT)
                .unwrap_or_else(|_| panic!("no line holding {part:?}; seen: {:#?}", self.seen));
            let found = line.contains(part);
            self.seen.push(line);
            if found {
                return;
            }
        }
    }

    /// No line arrives for this long.
    pub fn quiet(&mut self, how_long: Duration) {
        if let Ok(line) = self.lines.recv_timeout(how_long) {
            panic!("expected silence, got {line:?}");
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
