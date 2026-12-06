//! Refreshes Claude.ai OAuth credentials. It runs the same refresh-token flow
//! Claude Code runs internally — same endpoint, same public client id — so the
//! tokens it obtains are exactly what a live session would write to
//! .credentials.json.

use std::time::Duration;

/// Anthropic's OAuth token endpoint.
pub const TOKEN_URL: &str = "https://console.anthropic.com/v1/oauth/token";

/// Claude Code's public OAuth client id (embedded in the CLI; not a secret —
/// public clients authenticate with the refresh token alone).
const CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";

/// A freshly-minted credential set. `expires_at` is unix milliseconds, the
/// unit .credentials.json uses.
///
/// `Debug` is written by hand so the tokens never reach a log: a `{:?}` of
/// this struct prints their lengths, not their values.
#[derive(Clone)]
pub struct Tokens {
    pub access_token: String,
    /// May rotate: persist it or the account strands.
    pub refresh_token: String,
    pub expires_at: i64,
}

impl std::fmt::Debug for Tokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tokens")
            .field("access_token", &Redacted(&self.access_token))
            .field("refresh_token", &Redacted(&self.refresh_token))
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// Prints `<redacted N bytes>` for a secret, or `""` when it is empty (an empty
/// token is a fact worth seeing in a debug dump; its value never is).
pub struct Redacted<'a>(pub &'a str);

impl std::fmt::Debug for Redacted<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0.is_empty() {
            f.write_str("\"\"")
        } else {
            write!(f, "<redacted {} bytes>", self.0.len())
        }
    }
}

/// Why a refresh failed, typed, because the remedy depends on it: a rejected
/// refresh token needs a login, a network failure needs nothing but time. The
/// old `anyhow` error was matched by prose and every failure — an offline
/// laptop included — came out as "re-login".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefreshError {
    /// The endpoint refused the refresh token (HTTP 400/401/403). `code` is the
    /// OAuth `error` field when the body has one (`invalid_grant`…).
    Rejected { status: u16, code: String },
    /// Any other HTTP status (5xx, 429…): the server's problem, try later.
    Server(u16),
    /// The request never got an answer (DNS, connect, TLS, timeout).
    Network(String),
    /// An answer that is not a usable token response.
    BadResponse(String),
}

impl RefreshError {
    /// The refresh token itself is no good. For `invalid_grant` specifically
    /// that may also mean someone else (Claude Code) rotated it a moment ago.
    pub fn is_rejected(&self) -> bool {
        matches!(self, RefreshError::Rejected { .. })
    }

    /// The rotating-token race: the token was valid until another client used
    /// it. Worth re-reading the credential file before declaring a re-login.
    pub fn is_invalid_grant(&self) -> bool {
        matches!(self, RefreshError::Rejected { code, .. } if code == "invalid_grant")
    }
}

impl std::fmt::Display for RefreshError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RefreshError::Rejected { status, code } if code.is_empty() => write!(f, "refresh HTTP {status}"),
            RefreshError::Rejected { status, code } => write!(f, "refresh HTTP {status} ({code})"),
            RefreshError::Server(status) => write!(f, "refresh HTTP {status}"),
            RefreshError::Network(e) => write!(f, "refresh request failed: {e}"),
            RefreshError::BadResponse(e) => write!(f, "refresh response unusable: {e}"),
        }
    }
}

impl std::error::Error for RefreshError {}

/// Exchange a refresh token for a new access token. The caller MUST persist
/// the returned `refresh_token`: the endpoint may rotate it, invalidating the
/// one just used.
pub fn refresh(refresh_token: &str, timeout: Duration) -> Result<Tokens, RefreshError> {
    refresh_at(TOKEN_URL, refresh_token, timeout)
}

/// Testable core: refresh against an explicit endpoint URL.
pub fn refresh_at(url: &str, refresh_token: &str, timeout: Duration) -> Result<Tokens, RefreshError> {
    let body = serde_json::json!({
        "grant_type": "refresh_token",
        "refresh_token": refresh_token,
        "client_id": CLIENT_ID,
    })
    .to_string();

    let resp = ureq::post(url)
        .timeout(timeout)
        .set("Content-Type", "application/json")
        .set("User-Agent", "houston-oauth")
        .send_string(&body);

    let resp = match resp {
        Ok(r) => r,
        Err(ureq::Error::Status(status, r)) => return Err(classify_status(status, &r.into_string().unwrap_or_default())),
        Err(e) => return Err(RefreshError::Network(e.to_string())),
    };
    let text = resp.into_string().map_err(|e| RefreshError::Network(format!("reading refresh response: {e}")))?;
    parse_refresh(&text, refresh_token)
}

/// Classify an error status. 400/401/403 are the token's fault; the OAuth
/// `error` code is kept so `invalid_grant` can be told apart.
fn classify_status(status: u16, body: &str) -> RefreshError {
    if matches!(status, 400 | 401 | 403) {
        let code = serde_json::from_str::<serde_json::Value>(body)
            .ok()
            .and_then(|v| v.get("error").and_then(|e| e.as_str().map(str::to_string)))
            .unwrap_or_default();
        RefreshError::Rejected { status, code }
    } else {
        RefreshError::Server(status)
    }
}

/// Turn the token endpoint's JSON into `Tokens`, applying the two rules the
/// wire hides: a missing/zero `expires_in` becomes a modest lifetime (never
/// "already expired", which would storm the endpoint), and an absent
/// `refresh_token` means "not rotated — keep the current one". Pure, so it's
/// unit-tested without any network.
fn parse_refresh(text: &str, current_refresh: &str) -> Result<Tokens, RefreshError> {
    #[derive(serde::Deserialize)]
    struct R {
        access_token: String,
        #[serde(default)]
        refresh_token: String,
        #[serde(default)]
        expires_in: i64,
    }
    let r: R = serde_json::from_str(text).map_err(|e| RefreshError::BadResponse(format!("decoding: {e}")))?;
    if r.access_token.is_empty() {
        return Err(RefreshError::BadResponse("missing access_token".into()));
    }
    let exp_secs = if r.expires_in > 0 { r.expires_in } else { 3600 };
    let expires_at = chrono::Utc::now().timestamp_millis() + exp_secs * 1000;
    let refresh_out = if r.refresh_token.is_empty() {
        current_refresh.to_string()
    } else {
        r.refresh_token
    };
    Ok(Tokens { access_token: r.access_token, refresh_token: refresh_out, expires_at })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tokens_and_expiry() {
        let before = chrono::Utc::now().timestamp_millis();
        let tk = parse_refresh(
            r#"{"access_token":"new-access","refresh_token":"new-refresh","expires_in":3600}"#,
            "old-refresh",
        )
        .unwrap();
        assert_eq!(tk.access_token, "new-access");
        assert_eq!(tk.refresh_token, "new-refresh");
        assert!(tk.expires_at >= before + 3_600_000 && tk.expires_at <= before + 3_610_000);
    }

    #[test]
    fn keeps_current_refresh_when_not_rotated() {
        let tk = parse_refresh(r#"{"access_token":"a","expires_in":60}"#, "the-usual-one").unwrap();
        assert_eq!(tk.refresh_token, "the-usual-one");
    }

    #[test]
    fn zero_expires_in_becomes_a_modest_lifetime_not_expired() {
        let before = chrono::Utc::now().timestamp_millis();
        let tk = parse_refresh(r#"{"access_token":"a"}"#, "r").unwrap();
        assert!(tk.expires_at >= before + 3_600_000, "must not land already-expired");
    }

    #[test]
    fn missing_access_token_is_an_error() {
        assert!(parse_refresh(r#"{"refresh_token":"r"}"#, "r").is_err());
        assert!(parse_refresh("not json", "r").is_err());
    }

    #[test]
    fn statuses_are_classified_by_whose_fault_they_are() {
        let e = classify_status(400, r#"{"error":"invalid_grant","error_description":"x"}"#);
        assert!(e.is_rejected() && e.is_invalid_grant(), "{e:?}");
        let e = classify_status(401, "not json");
        assert!(e.is_rejected() && !e.is_invalid_grant(), "{e:?}");
        assert_eq!(classify_status(503, ""), RefreshError::Server(503));
        assert_eq!(classify_status(429, ""), RefreshError::Server(429));
    }

    #[test]
    fn debug_never_prints_a_token() {
        // Built, not written as literals: scripts/push.sh refuses a tree with
        // anything shaped like `token: "<value>"`, and it is right to.
        let fake = |kind: &str| format!("sk-ant-{kind}-SECRET");
        let t = Tokens { access_token: fake("oat01"), refresh_token: fake("ort01"), expires_at: 7 };
        let d = format!("{t:?}");
        assert!(!d.contains("SECRET"), "{d}");
        assert!(d.contains("redacted") && d.contains("expires_at: 7"), "{d}");
    }
}
