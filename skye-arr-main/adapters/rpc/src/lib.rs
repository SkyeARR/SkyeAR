//! RPC selection and connection status. Endpoints shown in status are redacted.
//!
//! Posture: redact_endpoint strips userinfo, query strings, and secret-shaped path segments before a status string is shown. This crate does not sign and skye does not dial it.
#![forbid(unsafe_code)]

pub mod rpc_selector;
pub mod high_quality_chain_connection;

pub use rpc_selector::Purpose;
pub use rpc_selector::TransportKind;
pub use rpc_selector::Provider;
pub use rpc_selector::TierStats;
pub use rpc_selector::ProviderStatus;
pub use rpc_selector::SelectorStatus;
pub use rpc_selector::RpcSelector;
pub use high_quality_chain_connection::ConnectionError;
pub use high_quality_chain_connection::BlockReference;
pub use high_quality_chain_connection::Confirmation;
pub use high_quality_chain_connection::SignatureStatus;
pub use high_quality_chain_connection::ChainTransport;
pub use high_quality_chain_connection::ConnectionStatus;
pub use high_quality_chain_connection::HighQualityChainConnection;

/// Status label for an RPC endpoint. Userinfo, query strings, and secret-shaped
/// path segments are removed. The raw endpoint is not returned.
pub(crate) fn redact_endpoint(endpoint: &str) -> String {
    let stripped = strip_userinfo(endpoint);
    let (head, query) = match stripped.split_once('?') {
        Some((head, _)) => (head, true),
        None => (stripped.as_str(), false),
    };
    let (scheme, rest) = match head.split_once("://") {
        Some((scheme, rest)) => (format!("{scheme}://"), rest),
        None => (String::new(), head),
    };
    let (authority, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, ""),
    };
    let path = path
        .split('/')
        .map(mask_segment)
        .collect::<Vec<_>>()
        .join("/");
    let mut out = format!("{scheme}{authority}{path}");
    if query {
        out.push_str("?***");
    }
    out
}

fn strip_userinfo(value: &str) -> String {
    let Some(scheme) = value.find("://") else {
        return value.to_string();
    };
    let start = scheme + 3;
    let end = value[start..]
        .find('/')
        .map(|index| start + index)
        .unwrap_or(value.len());
    let authority = &value[start..end];
    let Some(at) = authority.rfind('@') else {
        return value.to_string();
    };
    format!("{}{}{}", &value[..start], &authority[at + 1..], &value[end..])
}

fn mask_segment(part: &str) -> String {
    if part.is_empty() {
        return String::new();
    }
    let lower = part.to_ascii_lowercase();
    let secretish = ["key", "token", "secret", "pass", "mnemonic", "xprv", "auth"]
        .iter()
        .any(|needle| lower.contains(needle));
    let hexish = part.len() >= 16 && part.bytes().all(|byte| byte.is_ascii_hexdigit());
    if part.len() >= 12 || secretish || hexish {
        "***".to_owned()
    } else {
        part.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::redact_endpoint;

    #[test]
    fn credentials_do_not_survive_status_redaction() {
        let label = redact_endpoint(
            "https://user:s3cret@rpc.example/v2/abcd1234efgh5678?api_key=sekret",
        );
        assert!(!label.contains("user"));
        assert!(!label.contains("s3cret"));
        assert!(!label.contains("abcd1234efgh5678"));
        assert!(!label.contains("sekret"));
        assert!(label.contains("rpc.example"));
        assert!(label.contains("?***"));
    }
}
