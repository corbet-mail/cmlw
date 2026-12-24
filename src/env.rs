//! The environment, read as the Python program read it (defaults apply only to unset variables).

use std::ffi::OsString;
use std::path::PathBuf;

pub struct Config {
    pub data_dir: PathBuf,
    pub url: String,
    pub token_file: PathBuf,
    pub ca_file: PathBuf,
    pub namespace: String,
    pub name: String,
    pub interval: f64,
    pub debounce: f64,
    pub max_encoded: i128,
}

fn os(key: &str, default: &str) -> OsString {
    std::env::var_os(key).unwrap_or_else(|| default.into())
}

fn text(key: &str, default: &str) -> String {
    os(key, default).to_string_lossy().into_owned()
}

impl Config {
    pub fn from_env() -> Result<Config, String> {
        let mut host = text("KUBERNETES_SERVICE_HOST", "");
        if host.contains(':') {
            host = format!("[{host}]");
        }
        let url = match text("API_URL", "") {
            u if u.is_empty() => {
                format!("https://{host}:{}", text("KUBERNETES_SERVICE_PORT", "443"))
            }
            u => u,
        };
        let interval = float("INTERVAL", "60")?;
        let debounce = float("DEBOUNCE", "2")?;
        let max_encoded = int("MAX_ENCODED", &(900 * 1024).to_string())?;
        Ok(Config {
            data_dir: os("DATA_DIR", "/app/data").into(),
            url,
            token_file: os("TOKEN_FILE", "/sa/token").into(),
            ca_file: os("CA_FILE", "/sa/ca.crt").into(),
            namespace: text("NAMESPACE", "mail"),
            name: text("NAME", "bulwark-settings"),
            interval,
            debounce,
            max_encoded,
        })
    }
}

/// Digits with single underscores between them, as Python accepts in numbers; the underscores are removed.
fn underscores(s: &str) -> Option<String> {
    let b = s.as_bytes();
    for (i, &c) in b.iter().enumerate() {
        let digit = |j: usize| b.get(j).is_some_and(u8::is_ascii_digit);
        if c == b'_' && !(i > 0 && digit(i - 1) && digit(i + 1)) {
            return None;
        }
    }
    Some(s.replace('_', ""))
}

fn float(key: &str, default: &str) -> Result<f64, String> {
    underscores(text(key, default).trim())
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("{key} is not a number"))
}

fn int(key: &str, default: &str) -> Result<i128, String> {
    underscores(text(key, default).trim())
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("{key} is not a whole number"))
}

/// Python's `format(x, "g")`: six significant digits, trailing zeros removed.
pub fn general(x: f64) -> String {
    if x.is_nan() {
        return "nan".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "inf" } else { "-inf" }.into();
    }
    let sci = format!("{x:.5e}");
    let (mantissa, exponent) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let trim = |s: &str| {
        if s.contains('.') {
            s.trim_end_matches('0').trim_end_matches('.').to_string()
        } else {
            s.to_string()
        }
    };
    if !(-4..6).contains(&exponent) {
        let sign = if exponent < 0 { '-' } else { '+' };
        format!("{}e{sign}{:02}", trim(mantissa), exponent.abs())
    } else {
        trim(&format!("{x:.*}", (5 - exponent) as usize))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn general_matches_python() {
        for (x, want) in [
            (60.0, "60"),
            (7.0, "7"),
            (0.4, "0.4"),
            (2.5, "2.5"),
            (0.0, "0"),
            (-1.0, "-1"),
            (1234567.0, "1.23457e+06"),
            (100000.0, "100000"),
            (1000000.0, "1e+06"),
            (0.0001, "0.0001"),
            (0.00001, "1e-05"),
            (1.0 / 3.0, "0.333333"),
            (f64::INFINITY, "inf"),
            (f64::NAN, "nan"),
        ] {
            assert_eq!(general(x), want);
        }
    }

    #[test]
    fn underscores_as_python_takes_them() {
        assert_eq!(underscores("1_000").as_deref(), Some("1000"));
        assert_eq!(underscores("_1"), None);
        assert_eq!(underscores("1__0"), None);
        assert_eq!(underscores("1_"), None);
    }
}
