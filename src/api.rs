//! The two requests to the Kubernetes API: read the Secret, merge-patch it.
//!
//! The errors are the names of the exceptions of Python's `urllib`, because they stand in the log lines.

use std::collections::HashMap;
use std::io::{self, Read};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use ureq::http::{Method, Request};
use ureq::tls::{Certificate, PemItem, RootCerts, TlsConfig, parse_pem};

use crate::env::Config;
use crate::snapshot::os_error_name;

const KEY: &str = "data.tgz";
const TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug)]
pub struct ApiError(pub &'static str);

pub struct Api {
    agent: ureq::Agent,
    base: String,
    path: String,
    token_file: PathBuf,
}

impl Api {
    /// Fails only when the CA file of an https API cannot be used, which ends the program.
    pub fn new(cfg: &Config) -> Result<Api, String> {
        // rustls marks ring as deprecated for lack of post-quantum key exchange, which no API server asks for
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut tls = TlsConfig::builder()
            .unversioned_rustls_crypto_provider(provider)
            .root_certs(RootCerts::PlatformVerifier);
        if !cfg.ca_file.as_os_str().is_empty() && cfg.url.starts_with("https") {
            tls = tls.root_certs(RootCerts::Specific(Arc::new(certificates(&cfg.ca_file)?)));
        }
        let agent = ureq::Agent::config_builder()
            .tls_config(tls.build())
            .http_status_as_error(false)
            .max_redirects(0)
            .max_redirects_will_error(false)
            .max_idle_connections(0)
            .timeout_resolve(Some(TIMEOUT))
            .timeout_connect(Some(TIMEOUT))
            .timeout_send_request(Some(TIMEOUT))
            .timeout_send_body(Some(TIMEOUT))
            .timeout_recv_response(Some(TIMEOUT))
            .timeout_recv_body(Some(TIMEOUT))
            .user_agent(concat!("cmlw-settings-sync/", env!("CARGO_PKG_VERSION")))
            .build()
            .into();
        Ok(Api {
            agent,
            base: cfg.url.clone(),
            path: format!("/api/v1/namespaces/{}/secrets/{}", cfg.namespace, cfg.name),
            token_file: cfg.token_file.clone(),
        })
    }

    /// The stored archive, `None` while the Secret holds none.
    pub fn read(&self) -> Result<Option<Vec<u8>>, ApiError> {
        let secret = self.call(Method::GET, None)?;
        let Value::Object(secret) = secret else {
            return Err(ApiError("AttributeError"));
        };
        let value = match secret.get("data") {
            Some(Value::Object(data)) => data.get(KEY),
            Some(other) if truthy(other) => return Err(ApiError("AttributeError")),
            _ => None,
        };
        match value {
            Some(Value::String(text)) if !text.is_empty() => b64decode(text).map(Some),
            Some(other) if truthy(other) => Err(ApiError("TypeError")),
            _ => Ok(None),
        }
    }

    pub fn write(&self, blob: &[u8]) -> Result<(), ApiError> {
        // the spacing of Python's json.dumps
        let value = json!(STANDARD.encode(blob));
        let body = format!("{{\"data\": {{\"{KEY}\": {value}}}}}");
        self.call(Method::PATCH, Some(body.into_bytes())).map(drop)
    }

    fn call(&self, method: Method, body: Option<Vec<u8>>) -> Result<Value, ApiError> {
        let token = std::fs::read(&self.token_file).map_err(|e| ApiError(os_error_name(&e)))?;
        let token = String::from_utf8(token).map_err(|_| ApiError("UnicodeDecodeError"))?;
        let bearer = format!("Bearer {}", token.trim());
        let mut url = format!("{}{}", self.base, self.path);
        check_url(&url)?;
        let mut visited: HashMap<String, u32> = HashMap::new();
        loop {
            let mut request = Request::builder()
                .method(method.clone())
                .uri(&url)
                .header("Authorization", &bearer)
                .header("Accept", "application/json")
                .header("Connection", "close");
            if body.is_some() {
                request = request.header("Content-Type", "application/merge-patch+json");
            }
            let response = match &body {
                Some(body) => request
                    .body(body.as_slice())
                    .map_err(|_| ApiError("ValueError"))
                    .and_then(|r| self.agent.run(r).map_err(before_response)),
                None => request
                    .body(())
                    .map_err(|_| ApiError("ValueError"))
                    .and_then(|r| self.agent.run(r).map_err(before_response)),
            }?;
            let status = response.status().as_u16();
            // redirects of a GET are followed on the same server only, because the token goes along; a PATCH never
            if method == Method::GET && matches!(status, 301 | 302 | 303 | 307 | 308) {
                let next = response
                    .headers()
                    .get("location")
                    .and_then(|l| l.to_str().ok())
                    .and_then(|l| join(&url, l))
                    .filter(|next| origin(next) == origin(&url))
                    .ok_or(ApiError("HTTPError"))?;
                let seen = visited.get(&next).copied().unwrap_or(0);
                if seen >= 4 || visited.len() >= 10 {
                    return Err(ApiError("HTTPError"));
                }
                visited.insert(next.clone(), seen + 1);
                url = next;
                continue;
            }
            if !(200..300).contains(&status) {
                return Err(ApiError("HTTPError"));
            }
            let mut data = Vec::new();
            response
                .into_body()
                .into_reader()
                .read_to_end(&mut data)
                .map_err(|e| while_reading(&e))?;
            if std::str::from_utf8(&data).is_err() {
                return Err(ApiError("UnicodeDecodeError"));
            }
            return serde_json::from_slice(&data).map_err(|_| ApiError("JSONDecodeError"));
        }
    }
}

fn certificates(path: &std::path::Path) -> Result<Vec<Certificate<'static>>, String> {
    let pem = std::fs::read(path).map_err(|e| format!("cannot read the CA file: {e}"))?;
    let mut out = Vec::new();
    for item in parse_pem(&pem) {
        match item {
            Ok(PemItem::Certificate(c)) => out.push(c),
            Ok(_) => {}
            Err(_) => return Err("the CA file is not valid PEM".into()),
        }
    }
    if out.is_empty() {
        return Err("the CA file holds no certificate".into());
    }
    Ok(out)
}

/// What `urllib` rejects before it connects.
fn check_url(url: &str) -> Result<(), ApiError> {
    let Some((scheme, rest)) = url.split_once(':') else {
        return Err(ApiError("ValueError"));
    };
    if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")) {
        return Err(ApiError("URLError"));
    }
    let authority = rest.trim_start_matches('/');
    let authority = authority.split(['/', '?', '#']).next().unwrap_or("");
    if let Some((_, port)) = authority.rsplit_once(':')
        && !port.ends_with(']')
        && !port.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(ApiError("InvalidURL"));
    }
    Ok(())
}

fn join(base: &str, location: &str) -> Option<String> {
    let lower = location.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return Some(location.to_string());
    }
    if location.contains("://") {
        return None;
    }
    let (scheme, rest) = base.split_once("://")?;
    if let Some(net) = location.strip_prefix("//") {
        return Some(format!("{scheme}://{net}"));
    }
    let end = rest.find('/').unwrap_or(rest.len());
    let (authority, path) = rest.split_at(end);
    if location.starts_with('/') {
        return Some(format!("{scheme}://{authority}{location}"));
    }
    let dir = &path[..path.rfind('/').map_or(0, |i| i + 1)];
    Some(format!("{scheme}://{authority}{dir}{location}"))
}

/// Scheme, host and port of an absolute URL, as written.
fn origin(url: &str) -> Option<(String, String)> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    Some((scheme.to_ascii_lowercase(), authority.to_ascii_lowercase()))
}

fn before_response(e: ureq::Error) -> ApiError {
    use io::ErrorKind as K;
    use ureq::Timeout as T;
    ApiError(match e {
        ureq::Error::Timeout(T::Resolve | T::Connect | T::SendRequest | T::SendBody) => "URLError",
        ureq::Error::Timeout(_) => "TimeoutError",
        ureq::Error::Io(e) => match e.kind() {
            K::UnexpectedEof => "RemoteDisconnected",
            K::ConnectionReset => "ConnectionResetError",
            K::TimedOut => "TimeoutError",
            _ => "URLError",
        },
        ureq::Error::Protocol(_) => "BadStatusLine",
        _ => "URLError",
    })
}

fn while_reading(e: &io::Error) -> ApiError {
    use io::ErrorKind as K;
    let timeout = matches!(
        e.get_ref().and_then(|i| i.downcast_ref::<ureq::Error>()),
        Some(ureq::Error::Timeout(_))
    );
    ApiError(match e.kind() {
        _ if timeout => "TimeoutError",
        K::TimedOut => "TimeoutError",
        K::ConnectionReset => "ConnectionResetError",
        _ => "IncompleteRead",
    })
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Python's lenient `base64.b64decode`: other characters are skipped, the padding must be right.
fn b64decode(text: &str) -> Result<Vec<u8>, ApiError> {
    if !text.is_ascii() {
        return Err(ApiError("ValueError"));
    }
    let mut out = Vec::new();
    let (mut bits, mut quad, mut pads) = (0u32, 0, 0);
    for c in text.bytes() {
        if c == b'=' {
            pads += 1;
            if quad >= 2 && quad + pads >= 4 {
                return Ok(out);
            }
            continue;
        }
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => continue,
        };
        pads = 0;
        bits = (bits << 6) | u32::from(v);
        quad = (quad + 1) % 4;
        match quad {
            2 => out.push((bits >> 4) as u8),
            3 => out.push((bits >> 2) as u8),
            0 => out.push(bits as u8),
            _ => {}
        }
    }
    if quad == 0 {
        Ok(out)
    } else {
        // binascii.Error
        Err(ApiError("Error"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_as_python_takes_it() {
        assert_eq!(b64decode("eno=").unwrap(), b"zz");
        assert_eq!(b64decode("e n\no=").unwrap(), b"zz");
        assert_eq!(b64decode("eno=trailing").unwrap(), b"zz");
        assert_eq!(b64decode("====").unwrap(), b"");
        assert_eq!(b64decode("eno").unwrap_err().0, "Error");
        assert_eq!(b64decode("e").unwrap_err().0, "Error");
        assert_eq!(b64decode("\u{e9}").unwrap_err().0, "ValueError");
    }

    #[test]
    fn redirect_targets() {
        let base = "http://h:1/a/b";
        assert_eq!(join(base, "/x").unwrap(), "http://h:1/x");
        assert_eq!(join(base, "x").unwrap(), "http://h:1/a/x");
        assert_eq!(join(base, "//o/y").unwrap(), "http://o/y");
        assert_eq!(join(base, "https://o/y").unwrap(), "https://o/y");
        assert_eq!(join(base, "file:///etc"), None);
    }
}
