//! HTTP client construction. Phase 11a uses plain HTTP; the same builder is
//! the single place phase 11b will attach a CA bundle and client identity.

use std::time::Duration;

use anyhow::{bail, Context, Result};
use reqwest::blocking::{Client, Response};
use reqwest::header::{HeaderValue, AUTHORIZATION};
use serde_json::Value;

use crate::config::Settings;

/// Join a base server URL and an API path with exactly one slash.
pub fn api_url(base: &str, path: &str) -> String {
    let base = base.trim_end_matches('/');
    if path.starts_with('/') {
        format!("{base}{path}")
    } else {
        format!("{base}/{path}")
    }
}

/// `Authorization: Bearer <token>` header value.
pub fn auth_header(token: &str) -> Result<HeaderValue> {
    HeaderValue::from_str(&format!("Bearer {token}"))
        .context("token contains characters invalid in an HTTP header")
}

/// Build the blocking reqwest client. The CA and client identity are only
/// attached for `https://` bases. A partial client identity (certificate
/// without key, or the reverse) is rejected rather than silently ignored.
pub fn build_client(settings: &Settings) -> Result<Client> {
    let mut builder = Client::builder().timeout(Duration::from_secs(settings.timeout_secs.max(1)));
    if settings.server_url.starts_with("https://") {
        if let Some(path) = &settings.ca_cert {
            let pem = std::fs::read(path)
                .with_context(|| format!("reading CA certificate {}", path.display()))?;
            let cert = reqwest::Certificate::from_pem(&pem)
                .with_context(|| format!("parsing CA certificate {}", path.display()))?;
            builder = builder.add_root_certificate(cert);
        }
        match (&settings.client_cert, &settings.client_key) {
            (Some(cert_path), Some(key_path)) => {
                let mut pem = std::fs::read(cert_path).with_context(|| {
                    format!("reading client certificate {}", cert_path.display())
                })?;
                pem.push(b'\n');
                pem.extend(
                    std::fs::read(key_path)
                        .with_context(|| format!("reading client key {}", key_path.display()))?,
                );
                let identity = reqwest::Identity::from_pem(&pem)
                    .context("parsing client certificate/key pair")?;
                builder = builder.identity(identity);
            }
            (Some(_), None) | (None, Some(_)) => {
                bail!(
                    "client certificate and key must be configured together \
                     (client_cert and client_key, or --client-cert and --client-key)"
                );
            }
            (None, None) => {}
        }
    }
    builder.build().context("building HTTP client")
}

/// Map a transport failure to a message that distinguishes certificate/CA/
/// client-identity rejection from an HTTP status error. The base URL carries
/// no token, and no configured secret is echoed.
fn transport_error(err: reqwest::Error, base: &str) -> anyhow::Error {
    let mut chain = String::new();
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(&err);
    while let Some(cause) = source {
        if !chain.is_empty() {
            chain.push_str(": ");
        }
        chain.push_str(&cause.to_string());
        source = cause.source();
    }
    let lower = chain.to_lowercase();
    let tls_marker = [
        "certificate",
        "tls",
        "handshake",
        "unknown issuer",
        "invalid peer",
        "client cert",
        "no certificates",
    ]
    .iter()
    .any(|marker| lower.contains(marker));
    if base.starts_with("https://") && (err.is_connect() || tls_marker) {
        anyhow::anyhow!(
            "certificate/TLS error talking to {base}: the server certificate, CA, or client \
             identity was rejected; check --ca-cert, --client-cert, and --client-key ({chain})"
        )
    } else {
        anyhow::anyhow!("request to {base} failed: {err}")
    }
}

/// Blocking API client. Token values are held in memory and never rendered.
pub struct ApiClient {
    client: Client,
    base: String,
    token: Option<String>,
}

impl ApiClient {
    pub fn new(settings: &Settings) -> Result<Self> {
        Ok(Self {
            client: build_client(settings)?,
            base: settings.server_url.clone(),
            token: settings.token.clone(),
        })
    }

    fn auth(&self) -> Result<&str> {
        self.token
            .as_deref()
            .filter(|token| !token.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "no token configured: pass --token, set SCREEN_SPY_TOKEN, or run \
                     `screen-spy init --token ...`"
                )
            })
    }

    fn request(
        &self,
        method: reqwest::Method,
        path: &str,
    ) -> Result<reqwest::blocking::RequestBuilder> {
        let url = api_url(&self.base, path);
        let mut request = self.client.request(method, &url);
        if let Some(token) = self.token.as_deref() {
            request = request.header(AUTHORIZATION, auth_header(token)?);
        }
        Ok(request)
    }

    /// GET without requiring a token. `/health` is open.
    pub fn get_public(&self, path: &str) -> Result<Value> {
        let response = self
            .request(reqwest::Method::GET, path)?
            .send()
            .map_err(|err| transport_error(err, &self.base))?;
        let response = check_status(response)?;
        decode_json(response, path)
    }

    /// Authenticated GET returning JSON.
    pub fn get_json(&self, path: &str) -> Result<Value> {
        self.auth()?;
        let response = self
            .request(reqwest::Method::GET, path)?
            .send()
            .map_err(|err| transport_error(err, &self.base))?;
        let response = check_status(response)?;
        decode_json(response, path)
    }

    /// Authenticated GET returning raw bytes (snapshot, segment download).
    pub fn get_bytes(&self, path: &str) -> Result<Vec<u8>> {
        self.auth()?;
        let response = self
            .request(reqwest::Method::GET, path)?
            .send()
            .map_err(|err| transport_error(err, &self.base))?;
        let response = check_status(response)?;
        Ok(response.bytes()?.to_vec())
    }

    /// Authenticated POST with a JSON body.
    pub fn post_json(&self, path: &str, body: &Value) -> Result<Value> {
        self.auth()?;
        let response = self
            .request(reqwest::Method::POST, path)?
            .json(body)
            .send()
            .map_err(|err| transport_error(err, &self.base))?;
        let response = check_status(response)?;
        decode_json(response, path)
    }

    /// Authenticated POST with no body.
    pub fn post_empty(&self, path: &str) -> Result<Value> {
        self.auth()?;
        let response = self
            .request(reqwest::Method::POST, path)?
            .send()
            .map_err(|err| transport_error(err, &self.base))?;
        let response = check_status(response)?;
        decode_json(response, path)
    }
}

fn decode_json(response: Response, path: &str) -> Result<Value> {
    let body = response.text().context("reading response body")?;
    serde_json::from_str(&body).with_context(|| format!("decoding JSON response from {path}"))
}

/// Turn HTTP failures into clear messages and a nonzero exit at the binary.
fn check_status(response: Response) -> Result<Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let body = response.text().unwrap_or_default();
    let detail = serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|value| {
            value
                .get("error")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .filter(|detail| !detail.is_empty())
        .unwrap_or_else(|| body.trim().to_string());
    let detail = if detail.is_empty() {
        "no detail".to_string()
    } else {
        detail
    };
    let message = match status.as_u16() {
        401 => format!("unauthorized (HTTP 401): {detail}"),
        404 => format!("not found (HTTP 404): {detail}"),
        502 => format!("bad gateway (HTTP 502): {detail}"),
        503 => format!("service unavailable (HTTP 503): {detail}"),
        _ => {
            if let Some(reason) = status.canonical_reason() {
                format!(
                    "request failed (HTTP {} {reason}): {detail}",
                    status.as_u16()
                )
            } else {
                format!("request failed (HTTP {}): {detail}", status.as_u16())
            }
        }
    };
    bail!(message)
}
