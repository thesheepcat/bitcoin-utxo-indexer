//! A small JSON-RPC client for bitcoind: single calls, batches, HTTP Basic
//! authentication, per-call timeouts.
//!
//! Credentials come either from bitcoind's cookie file or from an explicit
//! user name plus a password read from its own file; see [`Credentials`].

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{json, Value};

/// Why an RPC call failed. Every message names the method and, for an
/// RPC-level failure, Core's error code and message (SPEC §9).
#[derive(Debug, Clone, thiserror::Error)]
pub enum RpcError {
    /// The HTTP request could not be made or completed.
    #[error("RPC {method}: cannot reach bitcoind: {message}")]
    Transport { method: String, message: String },
    /// bitcoind refused the credentials.
    #[error("RPC {method}: bitcoind rejected the credentials (HTTP 401)")]
    Auth { method: String },
    /// A non-success HTTP status that is not an RPC-level error.
    #[error("RPC {method}: unexpected HTTP status {status}: {body}")]
    Http {
        method: String,
        status: u16,
        body: String,
    },
    /// bitcoind returned a JSON-RPC error object.
    #[error("RPC {method} failed with code {code}: {message}")]
    Rpc {
        method: String,
        code: i64,
        message: String,
    },
    /// The response was not shaped as expected.
    #[error("RPC {method}: unexpected response: {message}")]
    Protocol { method: String, message: String },
    /// The cookie file could not be read.
    #[error("cannot read RPC cookie file {path}: {message}")]
    Cookie { path: String, message: String },
    /// The configured credentials are not usable.
    #[error("RPC credentials are unusable: {message}")]
    Credentials { message: String },
}

impl RpcError {
    /// `true` when bitcoind rejected the credentials.
    pub fn is_auth(&self) -> bool {
        matches!(self, RpcError::Auth { .. })
    }

    /// Core's error code, when the failure was an RPC-level error.
    pub fn rpc_code(&self) -> Option<i64> {
        match self {
            RpcError::Rpc { code, .. } => Some(*code),
            _ => None,
        }
    }

    #[allow(dead_code)] // used by tests and ad-hoc diagnostics
    pub fn method(&self) -> &str {
        match self {
            RpcError::Transport { method, .. }
            | RpcError::Auth { method }
            | RpcError::Http { method, .. }
            | RpcError::Rpc { method, .. }
            | RpcError::Protocol { method, .. } => method,
            RpcError::Cookie { .. } | RpcError::Credentials { .. } => "<credentials>",
        }
    }
}

/// HTTP Basic credentials for bitcoind's RPC interface. Never logged.
///
/// The `Debug` implementation redacts both fields, so the whole value can be
/// put in a struct that something else derives `Debug` for without leaking.
#[derive(Clone)]
pub struct Credentials {
    user: String,
    password: String,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Credentials(<redacted>)")
    }
}

impl Credentials {
    /// Build credentials from an explicit user name and password.
    pub fn new(user: impl Into<String>, password: impl Into<String>) -> Result<Self, RpcError> {
        let user = user.into();
        let password = password.into();
        if user.is_empty() {
            return Err(RpcError::Credentials {
                message: "the RPC user name is empty".to_string(),
            });
        }
        if password.is_empty() {
            return Err(RpcError::Credentials {
                message: "the RPC password is empty".to_string(),
            });
        }
        // A colon in the user name would make the Basic auth field ambiguous,
        // and bitcoind splits its own `rpcauth` entries on `:` too.
        if user.contains(':') {
            return Err(RpcError::Credentials {
                message: "the RPC user name must not contain a colon".to_string(),
            });
        }
        Ok(Credentials { user, password })
    }

    /// The user name, for log messages. Safe to log; the password is not.
    pub fn user(&self) -> &str {
        &self.user
    }
}

/// Read bitcoind's cookie file. Its contents are `__cookie__:<password>`,
/// with no trailing newline, and it is regenerated on every node restart.
pub fn read_cookie(path: &Path) -> Result<Credentials, RpcError> {
    let raw = std::fs::read_to_string(path).map_err(|e| RpcError::Cookie {
        path: path.display().to_string(),
        message: if e.kind() == std::io::ErrorKind::NotFound {
            // By far the most likely cause, now that an explicit user and
            // password are the documented default.
            format!(
                "{}. bitcoind writes no cookie at all when bitcoin.conf sets \
                 rpcpassword=; either set auth = \"userpass\" here, or switch \
                 bitcoin.conf to rpcauth=, which keeps the cookie working",
                e
            )
        } else {
            e.to_string()
        },
    })?;
    let raw = raw.trim_end_matches(['\n', '\r']);
    let (user, password) = raw.split_once(':').ok_or_else(|| RpcError::Cookie {
        path: path.display().to_string(),
        message: "expected the form __cookie__:<password>".to_string(),
    })?;
    if user.is_empty() || password.is_empty() {
        return Err(RpcError::Cookie {
            path: path.display().to_string(),
            message: "cookie file is empty or malformed".to_string(),
        });
    }
    Ok(Credentials {
        user: user.to_string(),
        password: password.to_string(),
    })
}

/// One request in a batch: a method name and its positional parameters.
#[derive(Debug, Clone)]
pub struct Request {
    pub method: String,
    pub params: Vec<Value>,
}

impl Request {
    pub fn new(method: impl Into<String>, params: Vec<Value>) -> Self {
        Request {
            method: method.into(),
            params,
        }
    }
}

/// JSON-RPC 1.0 client over plain HTTP.
pub struct RpcClient {
    http: reqwest::Client,
    url: String,
    credentials: Credentials,
    timeout: Duration,
    next_id: AtomicU64,
}

impl RpcClient {
    pub fn new(url: &str, credentials: Credentials, timeout_s: u64) -> Result<Self, RpcError> {
        let http = reqwest::Client::builder()
            .build()
            .map_err(|e| RpcError::Transport {
                method: "<init>".to_string(),
                message: e.to_string(),
            })?;
        Ok(RpcClient {
            http,
            url: url.to_string(),
            credentials,
            timeout: Duration::from_secs(timeout_s),
            next_id: AtomicU64::new(1),
        })
    }

    fn take_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// A single call with the configured timeout.
    pub async fn call(&self, method: &str, params: Vec<Value>) -> Result<Value, RpcError> {
        self.call_inner(method, params, Some(self.timeout)).await
    }

    /// A single call with no timeout at all, for `dumptxoutset` (SPEC §9 P2).
    pub async fn call_no_timeout(
        &self,
        method: &str,
        params: Vec<Value>,
    ) -> Result<Value, RpcError> {
        self.call_inner(method, params, None).await
    }

    async fn call_inner(
        &self,
        method: &str,
        params: Vec<Value>,
        timeout: Option<Duration>,
    ) -> Result<Value, RpcError> {
        let id = self.take_id();
        let body = json!({
            "jsonrpc": "1.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let text = self.post(method, &body, timeout).await?;
        let value: Value = serde_json::from_str(&text).map_err(|e| RpcError::Protocol {
            method: method.to_string(),
            message: format!("invalid JSON: {} (body: {})", e, truncate(&text, 400)),
        })?;
        let obj = value.as_object().ok_or_else(|| RpcError::Protocol {
            method: method.to_string(),
            message: format!("expected a JSON object, got {}", truncate(&text, 200)),
        })?;
        extract_result(method, obj)
    }

    /// A batch: one HTTP call carrying a JSON array of request objects.
    ///
    /// The returned vector has one entry per request, in the order given;
    /// responses are matched back by `id`.
    pub async fn batch(
        &self,
        requests: &[Request],
    ) -> Result<Vec<Result<Value, RpcError>>, RpcError> {
        if requests.is_empty() {
            return Ok(Vec::new());
        }
        let label = batch_label(requests);
        let mut ids = Vec::with_capacity(requests.len());
        let payload: Vec<Value> = requests
            .iter()
            .map(|r| {
                let id = self.take_id();
                ids.push(id);
                json!({
                    "jsonrpc": "1.0",
                    "id": id,
                    "method": r.method,
                    "params": r.params,
                })
            })
            .collect();
        let body = Value::Array(payload);
        let text = self.post(&label, &body, Some(self.timeout)).await?;
        let value: Value = serde_json::from_str(&text).map_err(|e| RpcError::Protocol {
            method: label.clone(),
            message: format!("invalid JSON: {} (body: {})", e, truncate(&text, 400)),
        })?;
        let array = value.as_array().ok_or_else(|| RpcError::Protocol {
            method: label.clone(),
            message: format!(
                "expected a JSON array of {} responses, got {}",
                requests.len(),
                truncate(&text, 200)
            ),
        })?;
        if array.len() != requests.len() {
            return Err(RpcError::Protocol {
                method: label.clone(),
                message: format!("expected {} responses, got {}", requests.len(), array.len()),
            });
        }

        // Index the responses by id so order changes do not matter.
        let mut by_id: std::collections::HashMap<u64, &Value> =
            std::collections::HashMap::with_capacity(array.len());
        for item in array {
            let obj = item.as_object().ok_or_else(|| RpcError::Protocol {
                method: label.clone(),
                message: "a batch response entry is not an object".to_string(),
            })?;
            let id = obj
                .get("id")
                .and_then(number_as_u64)
                .ok_or_else(|| RpcError::Protocol {
                    method: label.clone(),
                    message: "a batch response entry has no numeric id".to_string(),
                })?;
            by_id.insert(id, item);
        }

        let mut out = Vec::with_capacity(requests.len());
        for (req, id) in requests.iter().zip(ids) {
            let Some(item) = by_id.get(&id) else {
                return Err(RpcError::Protocol {
                    method: label.clone(),
                    message: format!("no batch response with id {} (method {})", id, req.method),
                });
            };
            let obj = item.as_object().expect("checked above");
            out.push(extract_result(&req.method, obj));
        }
        Ok(out)
    }

    async fn post(
        &self,
        method: &str,
        body: &Value,
        timeout: Option<Duration>,
    ) -> Result<String, RpcError> {
        let mut req = self
            .http
            .post(&self.url)
            .basic_auth(&self.credentials.user, Some(&self.credentials.password))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .json(body);
        if let Some(t) = timeout {
            req = req.timeout(t);
        }
        let response = req.send().await.map_err(|e| RpcError::Transport {
            method: method.to_string(),
            message: e.to_string(),
        })?;
        let status = response.status();
        let text = response.text().await.map_err(|e| RpcError::Transport {
            method: method.to_string(),
            message: format!("cannot read response body: {}", e),
        })?;
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(RpcError::Auth {
                method: method.to_string(),
            });
        }
        // bitcoind returns 500 with a JSON-RPC error body for method errors, so
        // only treat a status as fatal when the body is not JSON-RPC.
        if !status.is_success() && serde_json::from_str::<Value>(&text).is_err() {
            return Err(RpcError::Http {
                method: method.to_string(),
                status: status.as_u16(),
                body: truncate(&text, 400),
            });
        }
        Ok(text)
    }
}

fn extract_result(method: &str, obj: &serde_json::Map<String, Value>) -> Result<Value, RpcError> {
    match obj.get("error") {
        Some(Value::Null) | None => {}
        Some(err) => {
            let code = err.get("code").and_then(number_as_i64).unwrap_or(0);
            let message = err
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("(no message)")
                .to_string();
            return Err(RpcError::Rpc {
                method: method.to_string(),
                code,
                message,
            });
        }
    }
    match obj.get("result") {
        Some(v) => Ok(v.clone()),
        None => Err(RpcError::Protocol {
            method: method.to_string(),
            message: "response has neither result nor error".to_string(),
        }),
    }
}

fn batch_label(requests: &[Request]) -> String {
    let first = &requests[0].method;
    if requests.iter().all(|r| &r.method == first) {
        format!("{} (batch of {})", first, requests.len())
    } else {
        format!("batch of {}", requests.len())
    }
}

/// Read a JSON number as `u64`, working with `arbitrary_precision` on.
pub fn number_as_u64(v: &Value) -> Option<u64> {
    match v {
        Value::Number(n) => n.as_u64().or_else(|| n.as_str().parse::<u64>().ok()),
        Value::String(s) => s.parse::<u64>().ok(),
        _ => None,
    }
}

/// Read a JSON number as `i64`, working with `arbitrary_precision` on.
pub fn number_as_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_str().parse::<i64>().ok()),
        Value::String(s) => s.parse::<i64>().ok(),
        _ => None,
    }
}

/// Read a JSON number as `u32`.
pub fn number_as_u32(v: &Value) -> Option<u32> {
    number_as_u64(v).and_then(|n| u32::try_from(n).ok())
}

/// The exact decimal text of a JSON number, without going through a float.
pub fn number_text(v: &Value) -> Option<String> {
    match v {
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) => Some(s.clone()),
        _ => None,
    }
}

/// Convert an exact BTC decimal (as produced by `ValueFromAmount`) to
/// satoshis, without floating point (SPEC §9 P6 check 3).
pub fn btc_decimal_to_sats(text: &str) -> Option<u64> {
    let t = text.trim();
    if t.is_empty() {
        return None;
    }
    let t = t.strip_prefix('+').unwrap_or(t);
    if t.starts_with('-') {
        return None; // UTXO amounts are never negative
    }
    let (int_part, frac_part) = match t.split_once('.') {
        Some((i, f)) => (i, f),
        None => (t, ""),
    };
    if int_part.is_empty() && frac_part.is_empty() {
        return None;
    }
    if !int_part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if !frac_part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if frac_part.len() > 8 {
        // More than satoshi precision: only trailing zeros are acceptable.
        if frac_part[8..].bytes().any(|b| b != b'0') {
            return None;
        }
    }
    let whole: u64 = if int_part.is_empty() {
        0
    } else {
        int_part.parse().ok()?
    };
    let mut frac_digits = [b'0'; 8];
    for (i, b) in frac_part.bytes().take(8).enumerate() {
        frac_digits[i] = b;
    }
    let frac: u64 = std::str::from_utf8(&frac_digits).ok()?.parse().ok()?;
    whole.checked_mul(100_000_000)?.checked_add(frac)
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        let mut end = max;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &s[..end])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookie_parsing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".cookie");
        std::fs::write(&path, "__cookie__:abc123").unwrap();
        let c = read_cookie(&path).unwrap();
        assert_eq!(c.user, "__cookie__");
        assert_eq!(c.password, "abc123");
        // A trailing newline is tolerated.
        std::fs::write(&path, "__cookie__:abc123\n").unwrap();
        assert_eq!(read_cookie(&path).unwrap().password, "abc123");
        // The debug output must not leak the password.
        let dbg = format!("{:?}", read_cookie(&path).unwrap());
        assert!(!dbg.contains("abc123"), "{}", dbg);
    }

    #[test]
    fn cookie_errors() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope");
        let e = read_cookie(&missing).unwrap_err();
        assert!(matches!(e, RpcError::Cookie { .. }));
        // A missing cookie is usually rpcpassword= suppressing it, so the
        // message has to say so rather than just "No such file".
        let text = e.to_string();
        assert!(text.contains("rpcpassword="), "{}", text);
        assert!(text.contains("auth = \"userpass\""), "{}", text);
        assert!(text.contains("rpcauth="), "{}", text);
        let path = dir.path().join(".cookie");
        std::fs::write(&path, "no-colon-here").unwrap();
        assert!(read_cookie(&path).is_err());
        std::fs::write(&path, "__cookie__:").unwrap();
        assert!(read_cookie(&path).is_err());
        std::fs::write(&path, "").unwrap();
        assert!(read_cookie(&path).is_err());
    }

    #[test]
    fn explicit_credentials() {
        let c = Credentials::new("utxoset", "s3cret").unwrap();
        assert_eq!(c.user(), "utxoset");
        // Neither Debug nor Display may leak the password.
        let dbg = format!("{:?}", c);
        assert!(!dbg.contains("s3cret"), "{}", dbg);
        assert_eq!(dbg, "Credentials(<redacted>)");

        for (user, pass) in [("", "p"), ("u", ""), ("", "")] {
            assert!(
                Credentials::new(user, pass).is_err(),
                "({:?}, {:?}) must be rejected",
                user,
                pass
            );
        }
        // A colon in the user name would make the Basic auth field ambiguous.
        assert!(Credentials::new("utx:oset", "p").is_err());
        // A colon in the password is fine: only the first one separates.
        assert!(Credentials::new("utxoset", "a:b").is_ok());
    }

    #[test]
    fn credential_errors_name_the_credentials_not_a_method() {
        let e = RpcError::Credentials {
            message: "the RPC password is empty".to_string(),
        };
        assert_eq!(e.method(), "<credentials>");
        assert!(!e.is_auth());
        assert!(e.to_string().contains("password is empty"), "{}", e);
    }

    #[test]
    fn extracts_results_and_errors() {
        let ok: Value = serde_json::from_str(r#"{"result":{"a":1},"error":null,"id":1}"#).unwrap();
        let v = extract_result("m", ok.as_object().unwrap()).unwrap();
        assert_eq!(v["a"], json!(1));

        let bad: Value = serde_json::from_str(
            r#"{"result":null,"error":{"code":-8,"message":"Block height out of range"},"id":2}"#,
        )
        .unwrap();
        let e = extract_result("getblockhash", bad.as_object().unwrap()).unwrap_err();
        assert_eq!(e.rpc_code(), Some(-8));
        assert_eq!(e.method(), "getblockhash");
        assert!(e.to_string().contains("out of range"), "{}", e);
        assert!(e.to_string().contains("-8"), "{}", e);

        // A null result (a spent output from gettxout) is a value, not an error.
        let null: Value = serde_json::from_str(r#"{"result":null,"error":null,"id":3}"#).unwrap();
        assert_eq!(
            extract_result("gettxout", null.as_object().unwrap()).unwrap(),
            Value::Null
        );

        // Neither result nor error.
        let weird: Value = serde_json::from_str(r#"{"id":4}"#).unwrap();
        assert!(matches!(
            extract_result("m", weird.as_object().unwrap()),
            Err(RpcError::Protocol { .. })
        ));
    }

    #[test]
    fn number_helpers_work_with_arbitrary_precision() {
        let v: Value =
            serde_json::from_str(r#"{"n":164012345,"big":1987654321000000,"neg":-8}"#).unwrap();
        assert_eq!(number_as_u64(&v["n"]), Some(164_012_345));
        assert_eq!(number_as_u32(&v["n"]), Some(164_012_345));
        assert_eq!(number_as_u64(&v["big"]), Some(1_987_654_321_000_000));
        assert_eq!(number_as_i64(&v["neg"]), Some(-8));
        assert_eq!(number_as_u64(&v["neg"]), None);
        // A value too large for u32.
        assert_eq!(number_as_u32(&v["big"]), None);
    }

    #[test]
    fn amount_text_is_exact() {
        // serde_json's arbitrary_precision keeps the digits as written.
        let v: Value = serde_json::from_str(r#"{"value":0.00012345}"#).unwrap();
        assert_eq!(number_text(&v["value"]).as_deref(), Some("0.00012345"));
        let v: Value = serde_json::from_str(r#"{"value":20999999.97690000}"#).unwrap();
        assert_eq!(
            number_text(&v["value"]).as_deref(),
            Some("20999999.97690000")
        );
    }

    #[test]
    fn btc_to_sats_conversion() {
        assert_eq!(btc_decimal_to_sats("0.00000000"), Some(0));
        assert_eq!(btc_decimal_to_sats("0.00000001"), Some(1));
        assert_eq!(btc_decimal_to_sats("0.00012345"), Some(12_345));
        assert_eq!(btc_decimal_to_sats("1.00000000"), Some(100_000_000));
        assert_eq!(btc_decimal_to_sats("50.00000000"), Some(5_000_000_000));
        assert_eq!(
            btc_decimal_to_sats("21000000.00000000"),
            Some(2_100_000_000_000_000)
        );
        assert_eq!(
            btc_decimal_to_sats("19876543.21000000"),
            Some(1_987_654_321_000_000)
        );
        // Shorter and longer forms.
        assert_eq!(btc_decimal_to_sats("1"), Some(100_000_000));
        assert_eq!(btc_decimal_to_sats("1.5"), Some(150_000_000));
        assert_eq!(btc_decimal_to_sats(".5"), Some(50_000_000));
        assert_eq!(btc_decimal_to_sats("1.000000000"), Some(100_000_000));
        // Rejections.
        assert_eq!(btc_decimal_to_sats("1.000000001"), None);
        assert_eq!(btc_decimal_to_sats("-1.0"), None);
        assert_eq!(btc_decimal_to_sats("1e8"), None);
        assert_eq!(btc_decimal_to_sats("abc"), None);
        assert_eq!(btc_decimal_to_sats(""), None);
        assert_eq!(btc_decimal_to_sats("."), None);
    }

    #[test]
    fn btc_to_sats_is_exact_for_every_satoshi_in_a_range() {
        for sats in 0u64..5000 {
            let text = format!("{}.{:08}", sats / 100_000_000, sats % 100_000_000);
            assert_eq!(btc_decimal_to_sats(&text), Some(sats), "{}", text);
        }
        for sats in [
            1u64,
            99_999_999,
            100_000_000,
            100_000_001,
            2_100_000_000_000_000,
        ] {
            let text = format!("{}.{:08}", sats / 100_000_000, sats % 100_000_000);
            assert_eq!(btc_decimal_to_sats(&text), Some(sats), "{}", text);
        }
    }

    #[test]
    fn batch_label_is_informative() {
        let same = vec![
            Request::new("getblockhash", vec![json!(1)]),
            Request::new("getblockhash", vec![json!(2)]),
        ];
        assert_eq!(batch_label(&same), "getblockhash (batch of 2)");
        let mixed = vec![
            Request::new("getblockhash", vec![json!(1)]),
            Request::new("gettxout", vec![json!("ab"), json!(0)]),
        ];
        assert_eq!(batch_label(&mixed), "batch of 2");
    }

    #[test]
    fn truncation_is_char_safe() {
        assert_eq!(truncate("abc", 10), "abc");
        assert_eq!(truncate("abcdef", 3), "abc…");
        assert_eq!(truncate("aéb", 2), "a…");
    }
}
