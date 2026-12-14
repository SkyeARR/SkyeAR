//! Concrete JSON-RPC adapter over HTTP/1.1.
//!
//! `http://host:port` only. The body is size-capped. `send_raw_transaction`
//! accepts a hex payload and returns the result string. It does not retry.

#![forbid(unsafe_code)]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use serde::Deserialize;

const MAX_BODY: usize = 64 * 1024;

/// A parsed JSON-RPC outcome. Exactly one of result or error is set.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RpcOutcome {
    /// `result` when the call succeeded.
    pub result: Option<String>,
    /// Error message when the call failed.
    pub error: Option<String>,
}

/// Why a call or a parse failed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RpcClientError {
    /// The request was rejected locally.
    Refused(&'static str),
    /// The endpoint or the document failed.
    Unavailable(String),
}

#[derive(Debug, Deserialize)]
struct Envelope {
    #[serde(default)]
    jsonrpc: Option<String>,
    result: Option<serde_json::Value>,
    error: Option<serde_json::Value>,
}

/// HTTP JSON-RPC client.
#[derive(Clone, Debug)]
pub struct HttpJsonRpc {
    host: String,
    port: u16,
    timeout: Duration,
}

impl HttpJsonRpc {
    /// Parse `http://host:port`.
    pub fn connect(endpoint: &str) -> Result<Self, RpcClientError> {
        let (host, port) = parse_origin(endpoint)?;
        Ok(Self {
            host,
            port,
            timeout: Duration::from_secs(5),
        })
    }

    /// `eth_chainId` (or any method with no params).
    pub fn chain_id(&self) -> Result<String, RpcClientError> {
        let outcome = self.call("eth_chainId", "[]")?;
        outcome
            .result
            .ok_or(RpcClientError::Unavailable("chain id missing".into()))
    }

    /// `eth_sendRawTransaction`. `raw_hex` must be `0x` plus even hex.
    pub fn send_raw_transaction(&self, raw_hex: &str) -> Result<String, RpcClientError> {
        if !hex_payload(raw_hex) {
            return Err(RpcClientError::Refused("raw transaction is not hex"));
        }
        let params = format!("[\"{raw_hex}\"]");
        let outcome = self.call("eth_sendRawTransaction", &params)?;
        outcome.result.ok_or(RpcClientError::Unavailable(
            outcome.error.unwrap_or_else(|| "empty result".into()),
        ))
    }

    fn call(&self, method: &str, params_json: &str) -> Result<RpcOutcome, RpcClientError> {
        if !method
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            return Err(RpcClientError::Refused("method rejected"));
        }
        let body = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"{method}\",\"params\":{params_json}}}"
        );
        let response = http_post(&self.host, self.port, &body, self.timeout)?;
        parse_rpc_envelope(&response)
    }
}

/// Parse a JSON-RPC response. Fuzz target: must not panic.
pub fn parse_rpc_envelope(bytes: &[u8]) -> Result<RpcOutcome, RpcClientError> {
    if bytes.is_empty() || bytes.len() > MAX_BODY {
        return Err(RpcClientError::Refused("rpc body length rejected"));
    }
    let envelope: Envelope = serde_json::from_slice(bytes)
        .map_err(|_| RpcClientError::Unavailable("rpc document rejected".into()))?;
    if envelope.jsonrpc.as_deref() != Some("2.0") && envelope.jsonrpc.is_some() {
        return Err(RpcClientError::Refused("jsonrpc version rejected"));
    }
    match (envelope.result, envelope.error) {
        (Some(value), None) => Ok(RpcOutcome {
            result: Some(value_string(&value)?),
            error: None,
        }),
        (None, Some(value)) => Ok(RpcOutcome {
            result: None,
            error: Some(value_string(&value)?),
        }),
        _ => Err(RpcClientError::Refused(
            "rpc document needs exactly one of result or error",
        )),
    }
}

/// Fuzz entry. Parser failures are ignored. Panics are not.
pub fn fuzz_rpc(data: &[u8]) {
    let _ = parse_rpc_envelope(data);
    if let Ok(text) = std::str::from_utf8(data) {
        let _ = parse_origin(text);
        let _ = hex_payload(text);
    }
}

fn value_string(value: &serde_json::Value) -> Result<String, RpcClientError> {
    match value {
        serde_json::Value::String(text) => {
            if text.len() > 4096 {
                return Err(RpcClientError::Refused("rpc string is too long"));
            }
            Ok(text.clone())
        }
        other => {
            let text = other.to_string();
            if text.len() > 4096 {
                return Err(RpcClientError::Refused("rpc value is too long"));
            }
            Ok(text)
        }
    }
}

fn hex_payload(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("0x") else {
        return false;
    };
    !rest.is_empty()
        && rest.len() % 2 == 0
        && rest.len() <= 16_384
        && rest.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn parse_origin(endpoint: &str) -> Result<(String, u16), RpcClientError> {
    let rest = endpoint
        .strip_prefix("http://")
        .ok_or(RpcClientError::Refused(
            "only http:// endpoints are accepted",
        ))?;
    if rest.contains('@') || rest.contains('/') || rest.contains('?') {
        return Err(RpcClientError::Refused(
            "endpoint must be host and port only",
        ));
    }
    let (host, port_text) = rest
        .rsplit_once(':')
        .ok_or(RpcClientError::Refused("endpoint needs a port"))?;
    if host.is_empty() || host.len() > 253 {
        return Err(RpcClientError::Refused("host rejected"));
    }
    let port: u16 = port_text
        .parse()
        .map_err(|_| RpcClientError::Refused("port rejected"))?;
    if port == 0 {
        return Err(RpcClientError::Refused("port rejected"));
    }
    Ok((host.to_owned(), port))
}

fn http_post(
    host: &str,
    port: u16,
    body: &str,
    timeout: Duration,
) -> Result<Vec<u8>, RpcClientError> {
    let mut stream = TcpStream::connect((host, port))
        .map_err(|err| RpcClientError::Unavailable(err.to_string()))?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|err| RpcClientError::Unavailable(err.to_string()))?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|err| RpcClientError::Unavailable(err.to_string()))?;
    let request = format!(
        "POST / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|err| RpcClientError::Unavailable(err.to_string()))?;
    let mut raw = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        if raw.len() > MAX_BODY + 4096 {
            return Err(RpcClientError::Refused("response is too large"));
        }
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&chunk[..n]),
            Err(err) => return Err(RpcClientError::Unavailable(err.to_string())),
        }
    }
    let marker = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or(RpcClientError::Unavailable(
            "response has no header end".into(),
        ))?;
    let header = std::str::from_utf8(&raw[..marker])
        .map_err(|_| RpcClientError::Unavailable("headers are not utf-8".into()))?;
    let status = header
        .lines()
        .next()
        .ok_or(RpcClientError::Unavailable("no status".into()))?;
    if !status.starts_with("HTTP/1.1 200") && !status.starts_with("HTTP/1.0 200") {
        return Err(RpcClientError::Unavailable("rpc did not return 200".into()));
    }
    let body = &raw[marker + 4..];
    if body.len() > MAX_BODY {
        return Err(RpcClientError::Refused("response is too large"));
    }
    Ok(body.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    fn fail(msg: &str) -> ! {
        eprintln!("{msg}");
        std::process::exit(101);
    }

    #[test]
    fn parser_requires_one_outcome() {
        let ok_body = br#"{"jsonrpc":"2.0","id":1,"result":"0xabc"}"#;
        let parsed = match parse_rpc_envelope(ok_body) {
            Ok(parsed) => parsed,
            Err(err) => fail(&format!("{err:?}")),
        };
        assert_eq!(parsed.result.as_deref(), Some("0xabc"));
        assert!(parse_rpc_envelope(br#"{"jsonrpc":"2.0","result":"0x1","error":"no"}"#).is_err());
        fuzz_rpc(&[0, 1, 2, 255]);
        fuzz_rpc(b"");
    }

    #[test]
    fn send_raw_reaches_a_local_endpoint_and_dry_inputs_do_not() {
        let listener = match TcpListener::bind("127.0.0.1:0") {
            Ok(listener) => listener,
            Err(err) => fail(&err.to_string()),
        };
        let port = match listener.local_addr() {
            Ok(addr) => addr.port(),
            Err(err) => fail(&err.to_string()),
        };
        thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let body = br#"{"jsonrpc":"2.0","id":1,"result":"0xhash"}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.write_all(body);
        });
        let client = match HttpJsonRpc::connect(&format!("http://127.0.0.1:{port}")) {
            Ok(client) => client,
            Err(err) => fail(&format!("{err:?}")),
        };
        assert!(client.send_raw_transaction("nope").is_err());
        let hash = match client.send_raw_transaction("0xabcd") {
            Ok(hash) => hash,
            Err(err) => fail(&format!("{err:?}")),
        };
        assert_eq!(hash, "0xhash");
    }
}
