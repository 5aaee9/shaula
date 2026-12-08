//! Embedded UI assets, served only behind the global OIDC boundary.

use axum::{
    body::Body,
    http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use rust_embed::Embed;

const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; font-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'";

#[derive(Embed)]
#[folder = "../../web/dist/"]
struct WebAssets;

pub(crate) async fn serve(method: Method, uri: Uri, headers: HeaderMap) -> Response {
    let path = uri.path().trim_start_matches('/');
    // Never turn missing API endpoints or asset requests into successful HTML.
    if path == "api" || path.starts_with("api/") || matches!(path, "livez" | "readyz") {
        return StatusCode::NOT_FOUND.into_response();
    }
    if method != Method::GET && method != Method::HEAD {
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, HeaderValue::from_static("GET, HEAD"))],
        )
            .into_response();
    }
    // An embedded file is served as itself; any other app path is the shell.
    let (asset_path, asset) = match (!path.is_empty()).then(|| WebAssets::get(path)).flatten() {
        Some(asset) => (path, asset),
        None if crate::oidc::document(uri.path()) => match WebAssets::get("index.html") {
            Some(asset) => ("index.html", asset),
            None => return StatusCode::NOT_FOUND.into_response(),
        },
        None => return StatusCode::NOT_FOUND.into_response(),
    };
    let etag = format_etag(&asset.metadata.sha256_hash());
    let etag_value = HeaderValue::from_str(&etag);
    if let Ok(ref etag_hv) = etag_value {
        let matched = headers
            .get(header::IF_NONE_MATCH)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|raw| {
                raw.split(',')
                    .any(|tag| tag.trim() == etag || tag.trim() == "*")
            });
        if matched {
            return (
                StatusCode::NOT_MODIFIED,
                [
                    (header::ETAG, etag_hv.clone()),
                    (
                        header::CACHE_CONTROL,
                        HeaderValue::from_static("private, no-store"),
                    ),
                    (
                        header::X_CONTENT_TYPE_OPTIONS,
                        HeaderValue::from_static("nosniff"),
                    ),
                    (
                        header::REFERRER_POLICY,
                        HeaderValue::from_static("no-referrer"),
                    ),
                    (
                        header::CONTENT_SECURITY_POLICY,
                        HeaderValue::from_static(CSP),
                    ),
                ],
            )
                .into_response();
        }
    }
    let len = asset.data.len();
    let mime = mime_guess::from_path(asset_path).first_or_octet_stream();
    let mut response = (
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_str(mime.as_ref())
                    .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
            ),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, no-store"),
            ),
            (
                header::CONTENT_LENGTH,
                HeaderValue::from_str(&len.to_string())
                    .unwrap_or_else(|_| HeaderValue::from_static("0")),
            ),
            (
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            ),
            (
                header::REFERRER_POLICY,
                HeaderValue::from_static("no-referrer"),
            ),
            (
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static(CSP),
            ),
        ],
        asset.data,
    )
        .into_response();
    if let Ok(etag_hv) = etag_value {
        response.headers_mut().insert(header::ETAG, etag_hv);
    }
    if method == Method::HEAD {
        *response.body_mut() = Body::empty();
    }
    response
}

fn format_etag(hash: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(66);
    out.push('"');
    for &byte in hash {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests;
