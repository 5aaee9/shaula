use super::{config::https_url, AuthError, OidcConfig};
use jsonwebtoken::{jwk::JwkSet, DecodingKey};
use serde::{de::DeserializeOwned, Deserialize};
use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

pub(super) const TTL: Duration = Duration::from_secs(300);
const MAX_BODY: usize = 1024 * 1024;
#[cfg(test)]
#[path = "provider_tests.rs"]
mod tests;

#[derive(Clone, Deserialize)]
pub(super) struct Metadata {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub jwks_uri: String,
    pub response_types_supported: Vec<String>,
    pub subject_types_supported: Vec<String>,
    pub id_token_signing_alg_values_supported: Vec<String>,
    pub token_endpoint_auth_methods_supported: Option<Vec<String>>,
    pub scopes_supported: Option<Vec<String>>,
    pub code_challenge_methods_supported: Option<Vec<String>>,
}

/// Immutable view of the provider's discovery document and signing keys.
/// Readers clone the `Arc` holding it and never wait on network I/O.
#[derive(Clone)]
pub(super) struct ProviderSnapshot {
    pub metadata: Metadata,
    /// Every `kid` advertised by the JWKS, usable or not.
    kids: HashSet<String>,
    /// Verification keys, parsed once, for the `kid`s passing [`usable_key`].
    keys: HashMap<String, DecodingKey>,
    pub(super) loaded: Instant,
}

impl ProviderSnapshot {
    pub fn knows(&self, kid: &str) -> bool {
        self.kids.contains(kid)
    }

    pub fn key(&self, kid: &str) -> Option<&DecodingKey> {
        self.keys.get(kid)
    }

    pub fn expired(&self) -> bool {
        self.loaded.elapsed() >= TTL
    }

    pub async fn load(http: &reqwest::Client, config: &OidcConfig) -> Result<Self, AuthError> {
        let discovery = format!(
            "{}/.well-known/openid-configuration",
            config.issuer.trim_end_matches('/')
        );
        let metadata: Metadata = json(http.get(discovery)).await?;
        if metadata.issuer != config.issuer
            || !metadata
                .response_types_supported
                .iter()
                .any(|s| s == "code")
            || metadata.subject_types_supported.is_empty()
            || !metadata
                .id_token_signing_alg_values_supported
                .iter()
                .any(|s| s == "RS256")
            || metadata
                .token_endpoint_auth_methods_supported
                .as_ref()
                .is_some_and(|s| !s.iter().any(|s| s == "client_secret_basic"))
            || metadata
                .scopes_supported
                .as_ref()
                .is_some_and(|s| !s.iter().any(|s| s == "openid"))
            || metadata
                .code_challenge_methods_supported
                .as_ref()
                .is_some_and(|s| !s.iter().any(|s| s == "S256"))
        {
            return Err(AuthError::Provider);
        }
        for endpoint in [
            &metadata.authorization_endpoint,
            &metadata.token_endpoint,
            &metadata.jwks_uri,
        ] {
            https_url(endpoint).map_err(|_| AuthError::Provider)?;
        }
        let set: JwkSet = json(http.get(&metadata.jwks_uri)).await?;
        if set.keys.is_empty() || set.keys.len() > 64 {
            return Err(AuthError::Provider);
        }
        let mut kids = HashSet::new();
        let mut keys = HashMap::new();
        for jwk in &set.keys {
            let Some(kid) = jwk.common.key_id.as_ref() else {
                continue;
            };
            if !kids.insert(kid.clone()) {
                return Err(AuthError::Provider);
            }
            if let Some(key) = usable_key(jwk) {
                keys.insert(kid.clone(), key);
            }
        }
        if keys.is_empty() {
            return Err(AuthError::Provider);
        }
        Ok(Self {
            metadata,
            kids,
            keys,
            loaded: Instant::now(),
        })
    }
}

fn strip_leading_zeros(bytes: &[u8]) -> &[u8] {
    let first_nonzero = bytes.iter().position(|&b| b != 0).unwrap_or(bytes.len());
    &bytes[first_nonzero..]
}

fn usable_key(key: &jsonwebtoken::jwk::Jwk) -> Option<DecodingKey> {
    use base64::Engine;
    use jsonwebtoken::jwk::{AlgorithmParameters, KeyAlgorithm, KeyOperations, PublicKeyUse};
    let AlgorithmParameters::RSA(parameters) = &key.algorithm else {
        return None;
    };
    let modulus = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(&parameters.n)
        .ok()?;
    let exponent = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(&parameters.e)
        .ok()?;
    // Strip leading zero bytes emitted by fixed-width big-endian JWK encoders
    // (e.g. Kanidm 1.12.4 encodes e=65537 as 8-byte "AAAAAAABAAE"): ring's
    // PublicExponent::from_be_bytes rejects both len > 5 and leading zeros.
    let n = strip_leading_zeros(&modulus);
    let e = strip_leading_zeros(&exponent);
    if n.is_empty() || e.is_empty() {
        return None;
    }
    let bits = n
        .len()
        .saturating_mul(8)
        .saturating_sub(n.first().map_or(8, |byte| byte.leading_zeros() as usize));
    let strong_rsa = (2048..=8192).contains(&bits);
    let acceptable = strong_rsa
        && key
            .common
            .key_id
            .as_ref()
            .is_some_and(|kid| !kid.is_empty() && kid.len() <= 256)
        && key
            .common
            .public_key_use
            .as_ref()
            .is_none_or(|v| *v == PublicKeyUse::Signature)
        && key
            .common
            .key_algorithm
            .as_ref()
            .is_none_or(|v| *v == KeyAlgorithm::RS256)
        && key
            .common
            .key_operations
            .as_ref()
            .is_none_or(|v| v.contains(&KeyOperations::Verify));
    if !acceptable {
        return None;
    }
    Some(DecodingKey::from_rsa_raw_components(n, e))
}

pub(super) async fn json<T: DeserializeOwned>(
    request: reqwest::RequestBuilder,
) -> Result<T, AuthError> {
    let response = bounded(request).await?;
    if !response.status().is_success() {
        return Err(AuthError::Provider);
    }
    serde_json::from_slice(response.body()).map_err(|_| AuthError::Provider)
}

pub(super) async fn bounded(
    request: reqwest::RequestBuilder,
) -> Result<http::Response<Vec<u8>>, AuthError> {
    let response = request.send().await.map_err(|_| AuthError::Provider)?;
    bounded_body(response, AuthError::Provider).await
}

pub(super) async fn bounded_body(
    mut response: reqwest::Response,
    oversized: AuthError,
) -> Result<http::Response<Vec<u8>>, AuthError> {
    if response
        .content_length()
        .is_some_and(|n| n > MAX_BODY as u64)
    {
        return Err(oversized);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| AuthError::Provider)? {
        if body.len().saturating_add(chunk.len()) > MAX_BODY {
            return Err(oversized);
        }
        body.extend_from_slice(&chunk);
    }
    let mut result = http::Response::builder().status(response.status());
    if let Some(headers) = result.headers_mut() {
        *headers = response.headers().clone();
    }
    result.body(body).map_err(|_| AuthError::Provider)
}
