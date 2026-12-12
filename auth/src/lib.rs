//! RFC 7523 Ed25519 JWT-Bearer authentication for Leaflow project service accounts.

#[cfg(feature = "rest")]
mod imp {
    use std::path::Path;
    use std::sync::Arc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use base64::Engine;
    use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
    use chrono::{DateTime, Utc};
    use ring::signature::Ed25519KeyPair;
    use serde::{Deserialize, Serialize};
    use thiserror::Error;
    use tokio::sync::Mutex;
    use url::Url;

    /// Hosted RFC 7523 service account token exchange endpoint.
    pub const DEFAULT_TOKEN_URI: &str = "https://account.leaflow.cloud/api/v1/oauth/token";

    /// OAuth 2.0 RFC 7523 JWT-Bearer grant type accepted by IAM.
    pub const GRANT_TYPE_JWT_BEARER: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";

    /// Environment variable accepting a file path, inline JSON, or Base64 JSON.
    pub const ENV_CREDENTIALS: &str = "LEAFLOW_CREDENTIALS";

    /// Environment variable accepting Base64/Base64URL-encoded JSON credentials.
    pub const ENV_CREDENTIALS_BASE64: &str = "LEAFLOW_CREDENTIALS_BASE64";

    /// Split environment variables for authenticating without a credentials JSON file.
    pub const ENV_SERVICE_ACCOUNT_ID: &str = "LEAFLOW_SERVICE_ACCOUNT_ID";
    pub const ENV_SERVICE_ACCOUNT_KEY_ID: &str = "LEAFLOW_SERVICE_ACCOUNT_KEY_ID";
    pub const ENV_SERVICE_ACCOUNT_PRIVATE_KEY: &str = "LEAFLOW_SERVICE_ACCOUNT_PRIVATE_KEY";
    pub const ENV_TOKEN_URI: &str = "LEAFLOW_TOKEN_URI";

    const DEFAULT_ASSERTION_LIFETIME_SECS: u64 = 60;
    const MAX_ASSERTION_LIFETIME_SECS: u64 = 300;
    const DEFAULT_REFRESH_MARGIN: Duration = Duration::from_secs(60);

    #[derive(Debug, Error)]
    pub enum AuthError {
        #[error("no service account credentials configured in environment")]
        NoCredentials,
        #[error("invalid service account credentials: {0}")]
        InvalidCredentials(String),
        #[error("service account credentials were rejected by IAM (401)")]
        Rejected,
        #[error("service account token exchange rate limit exceeded (429)")]
        RateLimited,
        #[error("service account token exchange failed ({status}): {body}")]
        ExchangeHttp { status: u16, body: String },
        #[error("service account token exchange transport error: {0}")]
        Transport(#[from] reqwest::Error),
        #[error("service account token exchange failed: {0}")]
        Exchange(String),
    }

    /// Service account credentials matching the JSON returned by IAM key creation,
    /// or constructed from externally generated Ed25519 key material.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct Credentials {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub r#type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub project_id: Option<String>,
        pub service_account_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub name: Option<String>,
        pub key_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub algorithm: Option<String>,
        pub private_key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub token_uri: Option<String>,
    }

    impl Credentials {
        /// Parses credentials from raw JSON or Base64/Base64URL-encoded JSON.
        pub fn parse(input: &str) -> Result<Self, AuthError> {
            let trimmed = input.trim_start_matches('\u{feff}').trim();
            if trimmed.is_empty() {
                return Err(AuthError::InvalidCredentials("empty input".to_string()));
            }

            let json_bytes = if trimmed.starts_with('{') {
                trimmed.as_bytes().to_vec()
            } else {
                decode_base64_json(trimmed).ok_or_else(|| {
                    AuthError::InvalidCredentials(
                        "expected JSON or Base64-encoded JSON".to_string(),
                    )
                })?
            };

            let raw: Self = serde_json::from_slice(&json_bytes)
                .map_err(|err| AuthError::InvalidCredentials(err.to_string()))?;
            raw.normalize()
        }

        /// Loads credentials from a JSON (or Base64-encoded JSON) file.
        pub fn from_file(path: impl AsRef<Path>) -> Result<Self, AuthError> {
            let path = path.as_ref();
            let content = std::fs::read_to_string(path).map_err(|err| {
                AuthError::InvalidCredentials(format!("cannot read {}: {err}", path.display()))
            })?;
            Self::parse(&content)
        }

        /// Builds validated credentials from individual fields without a JSON file.
        /// `private_key` accepts PKCS#8 PEM, single-line PEM with literal `\n`,
        /// Base64-encoded PEM, or Base64-encoded PKCS#8 DER.
        pub fn from_parts(
            service_account_id: impl Into<String>,
            key_id: impl Into<String>,
            private_key: impl Into<String>,
            token_uri: Option<String>,
        ) -> Result<Self, AuthError> {
            Self {
                r#type: Some("service_account".to_string()),
                project_id: None,
                service_account_id: service_account_id.into(),
                name: None,
                key_id: key_id.into(),
                algorithm: Some("EdDSA".to_string()),
                private_key: private_key.into(),
                token_uri,
            }
            .normalize()
        }

        /// Resolves service account credentials from the process environment:
        /// 1. `LEAFLOW_CREDENTIALS` (inline JSON, Base64 JSON, or file path)
        /// 2. `LEAFLOW_CREDENTIALS_BASE64` (Base64/Base64URL JSON)
        /// 3. `LEAFLOW_SERVICE_ACCOUNT_ID` + `LEAFLOW_SERVICE_ACCOUNT_KEY_ID` + `LEAFLOW_SERVICE_ACCOUNT_PRIVATE_KEY`
        ///
        /// `LEAFLOW_TOKEN_URI` overrides `token_uri` when set.
        pub fn from_env() -> Result<Self, AuthError> {
            let env_non_empty = |key: &str| -> Option<String> {
                std::env::var(key)
                    .ok()
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty())
            };

            let mut creds = if let Some(val) = env_non_empty(ENV_CREDENTIALS) {
                if val.starts_with('{') || decode_base64_json(&val).is_some() {
                    Self::parse(&val)?
                } else {
                    Self::from_file(val)?
                }
            } else if let Some(b64) = env_non_empty(ENV_CREDENTIALS_BASE64) {
                let bytes = decode_base64_json(&b64).ok_or_else(|| {
                    AuthError::InvalidCredentials(format!(
                        "{ENV_CREDENTIALS_BASE64} is not valid Base64-encoded JSON"
                    ))
                })?;
                let raw: Self = serde_json::from_slice(&bytes)
                    .map_err(|err| AuthError::InvalidCredentials(err.to_string()))?;
                raw.normalize()?
            } else {
                let sa_id = env_non_empty(ENV_SERVICE_ACCOUNT_ID);
                let key_id = env_non_empty(ENV_SERVICE_ACCOUNT_KEY_ID);
                let priv_key = env_non_empty(ENV_SERVICE_ACCOUNT_PRIVATE_KEY);
                if sa_id.is_some() || key_id.is_some() || priv_key.is_some() {
                    Self::from_parts(
                        sa_id.unwrap_or_default(),
                        key_id.unwrap_or_default(),
                        priv_key.unwrap_or_default(),
                        env_non_empty(ENV_TOKEN_URI),
                    )?
                } else {
                    return Err(AuthError::NoCredentials);
                }
            };

            if let Some(override_uri) = env_non_empty(ENV_TOKEN_URI) {
                validate_token_uri(&override_uri)?;
                creds.token_uri = Some(override_uri);
            }

            Ok(creds)
        }

        /// Returns the effective RFC 7523 token endpoint URL.
        pub fn effective_token_uri(&self) -> &str {
            self.token_uri
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(DEFAULT_TOKEN_URI)
        }

        /// Signs a compact RFC 7523 EdDSA JWT bearer assertion for this credential.
        pub fn sign_assertion(
            &self,
            token_uri_override: Option<&str>,
            lifetime: Duration,
        ) -> Result<String, AuthError> {
            let normalized = self.clone().normalize()?;
            let uri = token_uri_override
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| normalized.effective_token_uri());
            validate_token_uri(uri)?;

            let der = parse_private_key_der(&normalized.private_key)?;
            let key_pair = Ed25519KeyPair::from_pkcs8_maybe_unchecked(&der).map_err(|_| {
                AuthError::InvalidCredentials("invalid PKCS#8 Ed25519 private_key".to_string())
            })?;

            sign_assertion_with_key(
                &normalized.service_account_id,
                &normalized.key_id,
                &key_pair,
                uri,
                lifetime,
            )
        }

        fn normalize(mut self) -> Result<Self, AuthError> {
            if let Some(kind) = self
                .r#type
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                && kind != "service_account"
            {
                return Err(AuthError::InvalidCredentials(format!(
                    "unsupported credential type {kind:?}"
                )));
            }
            self.r#type = Some("service_account".to_string());

            if let Some(alg) = self
                .algorithm
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                && alg != "EdDSA"
            {
                return Err(AuthError::InvalidCredentials(format!(
                    "unsupported algorithm {alg:?} (only EdDSA is supported)"
                )));
            }
            self.algorithm = Some("EdDSA".to_string());

            self.service_account_id = self.service_account_id.trim().to_string();
            if self.service_account_id.is_empty() {
                return Err(AuthError::InvalidCredentials(
                    "missing service_account_id".to_string(),
                ));
            }

            self.key_id = self.key_id.trim().to_string();
            if self.key_id.is_empty() {
                return Err(AuthError::InvalidCredentials("missing key_id".to_string()));
            }

            self.project_id = self
                .project_id
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            self.name = self
                .name
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());

            let der = parse_private_key_der(&self.private_key)?;
            Ed25519KeyPair::from_pkcs8_maybe_unchecked(&der).map_err(|_| {
                AuthError::InvalidCredentials("invalid PKCS#8 Ed25519 private_key".to_string())
            })?;
            self.private_key = to_canonical_pem(&der);

            let uri = self
                .token_uri
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(DEFAULT_TOKEN_URI)
                .to_string();
            validate_token_uri(&uri)?;
            self.token_uri = Some(uri);

            Ok(self)
        }
    }

    /// Exchanged project-scoped Bearer token returned by IAM.
    #[derive(Debug, Clone)]
    pub struct ExchangedToken {
        pub access_token: String,
        pub token_type: String,
        pub expires_at: DateTime<Utc>,
        pub expires_in: i64,
    }

    /// Concurrency-safe, caching service account token provider.
    ///
    /// Cloneable (`Arc`-backed) so it can be shared freely across async tasks.
    #[derive(Clone)]
    pub struct TokenProvider {
        inner: Arc<ProviderInner>,
    }

    struct ProviderInner {
        creds: Credentials,
        key_pair: Ed25519KeyPair,
        token_uri: String,
        http_client: reqwest::Client,
        refresh_margin: Duration,
        assertion_lifetime: Duration,
        cache: Mutex<Option<ExchangedToken>>,
    }

    impl TokenProvider {
        /// Validates credentials and constructs a caching `TokenProvider`.
        pub fn new(creds: Credentials) -> Result<Self, AuthError> {
            Self::with_client(creds, reqwest::Client::new())
        }

        /// Loads credentials via [`Credentials::from_env`] and builds a `TokenProvider`.
        pub fn from_env() -> Result<Self, AuthError> {
            Self::new(Credentials::from_env()?)
        }

        /// Loads credentials from a file path and builds a `TokenProvider`.
        pub fn from_file(path: impl AsRef<Path>) -> Result<Self, AuthError> {
            Self::new(Credentials::from_file(path)?)
        }

        /// Builds a `TokenProvider` using a custom `reqwest::Client`.
        pub fn with_client(
            creds: Credentials,
            http_client: reqwest::Client,
        ) -> Result<Self, AuthError> {
            let normalized = creds.normalize()?;
            let der = parse_private_key_der(&normalized.private_key)?;
            let key_pair = Ed25519KeyPair::from_pkcs8_maybe_unchecked(&der).map_err(|_| {
                AuthError::InvalidCredentials("invalid PKCS#8 Ed25519 private_key".to_string())
            })?;
            let token_uri = normalized.effective_token_uri().to_string();

            Ok(Self {
                inner: Arc::new(ProviderInner {
                    creds: normalized,
                    key_pair,
                    token_uri,
                    http_client,
                    refresh_margin: DEFAULT_REFRESH_MARGIN,
                    assertion_lifetime: Duration::from_secs(DEFAULT_ASSERTION_LIFETIME_SECS),
                    cache: Mutex::new(None),
                }),
            })
        }

        /// Returns the normalized credentials metadata.
        pub fn credentials(&self) -> &Credentials {
            &self.inner.creds
        }

        /// Returns a valid scoped Bearer token string, exchanging or refreshing as needed.
        pub async fn token(&self) -> Result<String, AuthError> {
            Ok(self.token_detail().await?.access_token)
        }

        /// Returns the cached or freshly exchanged [`ExchangedToken`].
        pub async fn token_detail(&self) -> Result<ExchangedToken, AuthError> {
            let mut guard = self.inner.cache.lock().await;
            if let Some(ref cached) = *guard
                && is_usable(cached, self.inner.refresh_margin)
            {
                return Ok(cached.clone());
            }

            let fresh = self.exchange().await?;
            *guard = Some(fresh.clone());
            Ok(fresh)
        }

        /// Clears the cached token so the next call forces a fresh exchange.
        pub async fn invalidate(&self) {
            let mut guard = self.inner.cache.lock().await;
            *guard = None;
        }

        async fn exchange(&self) -> Result<ExchangedToken, AuthError> {
            let assertion = sign_assertion_with_key(
                &self.inner.creds.service_account_id,
                &self.inner.creds.key_id,
                &self.inner.key_pair,
                &self.inner.token_uri,
                self.inner.assertion_lifetime,
            )?;

            #[derive(Serialize)]
            struct TokenExchangeRequest<'a> {
                grant_type: &'a str,
                assertion: &'a str,
            }

            let body = serde_json::to_vec(&TokenExchangeRequest {
                grant_type: GRANT_TYPE_JWT_BEARER,
                assertion: &assertion,
            })
            .map_err(|err| AuthError::Exchange(err.to_string()))?;

            let resp = self
                .inner
                .http_client
                .post(&self.inner.token_uri)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .header(reqwest::header::ACCEPT, "application/json")
                .body(body)
                .send()
                .await?;

            let status = resp.status();
            let raw = resp.bytes().await?;
            if !status.is_success() {
                return match status.as_u16() {
                    401 => Err(AuthError::Rejected),
                    429 => Err(AuthError::RateLimited),
                    code => Err(AuthError::ExchangeHttp {
                        status: code,
                        body: String::from_utf8_lossy(&raw).trim().to_string(),
                    }),
                };
            }

            #[derive(Deserialize)]
            struct TokenExchangeResponse {
                access_token: String,
                #[serde(default)]
                token_type: String,
                #[serde(default)]
                expires_in: i64,
                #[serde(default)]
                expires_at: Option<DateTime<Utc>>,
            }

            let parsed: TokenExchangeResponse = serde_json::from_slice(&raw)
                .map_err(|err| AuthError::Exchange(format!("invalid JSON response: {err}")))?;
            if parsed.access_token.is_empty() {
                return Err(AuthError::Exchange(
                    "empty access_token in response".to_string(),
                ));
            }

            let expires_at = parsed.expires_at.unwrap_or_else(|| {
                Utc::now() + chrono::Duration::seconds(parsed.expires_in.max(60))
            });
            let token_type = if parsed.token_type.is_empty() {
                "Bearer".to_string()
            } else {
                parsed.token_type
            };

            Ok(ExchangedToken {
                access_token: parsed.access_token,
                token_type,
                expires_at,
                expires_in: parsed.expires_in,
            })
        }
    }

    fn is_usable(tok: &ExchangedToken, margin: Duration) -> bool {
        if tok.access_token.is_empty() {
            return false;
        }
        let margin_secs =
            chrono::Duration::from_std(margin).unwrap_or_else(|_| chrono::Duration::seconds(60));
        Utc::now() + margin_secs < tok.expires_at
    }

    fn sign_assertion_with_key(
        service_account_id: &str,
        key_id: &str,
        key_pair: &Ed25519KeyPair,
        token_uri: &str,
        lifetime: Duration,
    ) -> Result<String, AuthError> {
        let secs = lifetime.as_secs();
        let effective_secs = if secs == 0 || secs > MAX_ASSERTION_LIFETIME_SECS {
            DEFAULT_ASSERTION_LIFETIME_SECS
        } else {
            secs
        };

        let iat = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|err| AuthError::Exchange(format!("system clock error: {err}")))?
            .as_secs();

        #[derive(Serialize)]
        struct Header<'a> {
            alg: &'a str,
            typ: &'a str,
            kid: &'a str,
        }

        #[derive(Serialize)]
        struct Claims<'a> {
            iss: &'a str,
            sub: &'a str,
            aud: &'a str,
            iat: u64,
            exp: u64,
        }

        let header_json = serde_json::to_vec(&Header {
            alg: "EdDSA",
            typ: "JWT",
            kid: key_id,
        })
        .map_err(|err| AuthError::Exchange(err.to_string()))?;

        let claims_json = serde_json::to_vec(&Claims {
            iss: service_account_id,
            sub: service_account_id,
            aud: token_uri,
            iat,
            exp: iat + effective_secs,
        })
        .map_err(|err| AuthError::Exchange(err.to_string()))?;

        let signing_input = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(header_json),
            URL_SAFE_NO_PAD.encode(claims_json)
        );
        let sig = key_pair.sign(signing_input.as_bytes());
        Ok(format!(
            "{}.{}",
            signing_input,
            URL_SAFE_NO_PAD.encode(sig.as_ref())
        ))
    }

    fn parse_private_key_der(raw: &str) -> Result<Vec<u8>, AuthError> {
        let mut trimmed = raw.trim().to_string();
        if trimmed.is_empty() {
            return Err(AuthError::InvalidCredentials(
                "missing private_key".to_string(),
            ));
        }

        if trimmed.contains("\\n") && !trimmed.contains('\n') {
            trimmed = trimmed.replace("\\r\\n", "\n").replace("\\n", "\n");
        }

        if let Some(der) = extract_pem_body(&trimmed) {
            return Ok(der);
        }

        if let Some(decoded) = decode_base64_any(&trimmed) {
            if let Ok(as_text) = std::str::from_utf8(&decoded)
                && let Some(nested) = extract_pem_body(as_text)
            {
                return Ok(nested);
            }
            return Ok(decoded);
        }

        Err(AuthError::InvalidCredentials(
            "private_key must be PKCS#8 PEM or Base64-encoded PEM/DER".to_string(),
        ))
    }

    fn extract_pem_body(text: &str) -> Option<Vec<u8>> {
        let start_marker = "-----BEGIN ";
        let begin_idx = text.find(start_marker)?;
        let after_prefix = begin_idx + start_marker.len();
        let body_start = text[after_prefix..].find("-----")? + after_prefix + 5;
        let end_idx = text[body_start..].find("-----END ")? + body_start;
        decode_base64_any(&text[body_start..end_idx])
    }

    fn to_canonical_pem(der: &[u8]) -> String {
        let encoded = STANDARD.encode(der);
        let mut out = String::from("-----BEGIN PRIVATE KEY-----\n");
        for chunk in encoded.as_bytes().chunks(64) {
            out.push_str(std::str::from_utf8(chunk).unwrap_or_default());
            out.push('\n');
        }
        out.push_str("-----END PRIVATE KEY-----\n");
        out
    }

    fn decode_base64_json(raw: &str) -> Option<Vec<u8>> {
        let decoded = decode_base64_any(raw)?;
        let stripped = decoded
            .strip_prefix(&[0xEF, 0xBB, 0xBF])
            .unwrap_or(&decoded);
        let first_non_ws = stripped.iter().position(|b| !b.is_ascii_whitespace())?;
        if stripped[first_non_ws] != b'{' {
            return None;
        }
        Some(stripped[first_non_ws..].to_vec())
    }

    fn decode_base64_any(raw: &str) -> Option<Vec<u8>> {
        let compact: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
        if compact.is_empty() {
            return None;
        }
        for engine in [&STANDARD, &STANDARD_NO_PAD, &URL_SAFE, &URL_SAFE_NO_PAD] {
            if let Ok(bytes) = engine.decode(compact.as_bytes())
                && !bytes.is_empty()
            {
                return Some(bytes);
            }
        }
        None
    }

    fn validate_token_uri(raw: &str) -> Result<(), AuthError> {
        let parsed = Url::parse(raw)
            .map_err(|_| AuthError::InvalidCredentials(format!("invalid token_uri {raw:?}")))?;
        if (parsed.scheme() != "http" && parsed.scheme() != "https") || parsed.host_str().is_none()
        {
            return Err(AuthError::InvalidCredentials(format!(
                "invalid token_uri {raw:?}"
            )));
        }
        Ok(())
    }
}

#[cfg(feature = "rest")]
pub use imp::*;
