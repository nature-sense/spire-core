// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 NatureSense

//! Talking to a board's HTTP surface — the upload endpoint next to its MCP one.
//!
//! MCP tool calls to a board go through `spire-core`'s MCP client; pushing a
//! cross-built test binary to it is plain HTTP, so that lives here.

use std::time::Duration;

/// Path of the device server's upload endpoint.
pub const UPLOAD_PATH: &str = "/upload";

/// Timeout for a single upload. Test binaries are small; a stalled board must
/// not hang the caller forever.
pub const UPLOAD_TIMEOUT_SECS: u64 = 120;

/// Outcome of a successful upload.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Uploaded {
    pub url: String,
    pub name: String,
    pub bytes: usize,
}

/// The board's upload endpoint, derived from its MCP URL.
///
/// `http://rpi5.local:8737/mcp` → `http://rpi5.local:8737/upload`. Any path on
/// the MCP URL is replaced (never appended to), so `/mcp`, `/` and a bare
/// `host:port` all resolve to the same place.
pub fn upload_endpoint(mcp_url: &str) -> Result<String, String> {
    let url = mcp_url.trim();
    if url.is_empty() {
        return Err("device.mcp.url is empty".to_string());
    }

    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| format!("device.mcp.url has no scheme: {url}"))?;
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() {
        return Err(format!("device.mcp.url has no host: {url}"));
    }

    Ok(format!("{scheme}://{authority}{UPLOAD_PATH}"))
}

/// The full upload URL for `name`.
pub fn upload_url(mcp_url: &str, name: &str) -> Result<String, String> {
    let endpoint = upload_endpoint(mcp_url)?;
    let name = name.trim();
    if name.is_empty() || name.contains('/') || name.contains('\\') {
        return Err(format!("invalid upload name: {name:?}"));
    }
    Ok(format!("{endpoint}/{name}"))
}

/// `PUT` a binary to the board's upload endpoint.
pub async fn upload_binary(
    url: &str,
    token: Option<&str>,
    name: &str,
    bytes: &[u8],
) -> Result<Uploaded, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(UPLOAD_TIMEOUT_SECS))
        .build()
        .map_err(|err| format!("HTTP client: {err}"))?;

    let mut request = client
        .put(url)
        .header("Content-Type", "application/octet-stream")
        .body(bytes.to_vec());
    if let Some(token) = token.map(str::trim).filter(|token| !token.is_empty()) {
        request = request.bearer_auth(token);
    }

    let response = request
        .send()
        .await
        .map_err(|err| format!("upload to {url} failed: {err}"))?;
    let status = response.status();
    let body = response.text().await.unwrap_or_default();

    if !status.is_success() {
        let detail = body.trim();
        return Err(if detail.is_empty() {
            format!("board rejected the upload ({status})")
        } else {
            format!("board rejected the upload ({status}): {detail}")
        });
    }

    Ok(Uploaded {
        url: url.to_string(),
        name: name.to_string(),
        bytes: bytes.len(),
    })
}
