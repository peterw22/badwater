// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Tingou Wu
//
// src/dispatcher/s3_plugin.rs
//
// S3 plugin: AWS SigV4-signed REST API client for S3-compatible storage.
//
// Implements Signature Version 4 request signing with pure-Rust crypto
// (hmac + sha2 from RustCrypto) — no AWS SDK pulled in, no native code.
// TLS uses rustls with webpki roots. The base URL and HTTP method are both
// configurable, making this work with any S3-compatible provider:
// AWS S3, Cloudflare R2, MinIO, Wasabi, DigitalOcean Spaces, etc.

use std::sync::Arc;

use anyhow::{anyhow, Result};
use hmac::{Hmac, Mac};
use reqwest::{Client, Method};
use sha2::{Digest, Sha256};
use tracing::{debug, info};

type HmacSha256 = Hmac<Sha256>;

// ─── Config ──────────────────────────────────────────────────────────────────

/// Configuration for the S3 storage plugin.
///
/// `base_url` selects the S3-compatible endpoint. Objects are fetched with
/// path-style URLs: `{base_url}/{bucket}/{object_key}`.
///
/// Provider examples:
///   AWS S3:          `https://s3.us-east-1.amazonaws.com`
///   Cloudflare R2:   `https://<account_id>.r2.cloudflarestorage.com`
///   MinIO:           `https://minio.example.com`
///   DO Spaces:       `https://nyc3.digitaloceanspaces.com`
///   Wasabi:          `https://s3.us-east-1.wasabisys.com`
#[derive(Debug, Clone)]
pub struct S3PluginConfig {
    pub bucket: String,
    /// AWS region name. Required for SigV4 signing even with non-AWS providers;
    /// use the region string expected by your provider (e.g. "auto" for R2).
    pub region: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    /// S3-compatible endpoint base URL, no trailing slash.
    pub base_url: String,
    /// HTTP method for object requests. Default: `"GET"`.
    /// Switch to `"HEAD"` to check existence without downloading the body.
    pub method: String,
}

// ─── Plugin ──────────────────────────────────────────────────────────────────

#[derive(Clone)]
pub struct S3Plugin {
    client: Client,
    pub config: S3PluginConfig,
}

fn build_client() -> Client {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

    let tls = rustls::ClientConfig::builder_with_provider(
        Arc::new(rustls::crypto::aws_lc_rs::default_provider()),
    )
    .with_safe_default_protocol_versions()
    .expect("TLS versions")
    .with_root_certificates(roots)
    .with_no_client_auth();

    Client::builder()
        .use_preconfigured_tls(tls)
        .build()
        .expect("HTTPS client")
}

impl S3Plugin {
    pub fn new(config: S3PluginConfig) -> Self {
        Self {
            client: build_client(),
            config,
        }
    }

    /// Fetch an S3 object and return its raw bytes.
    ///
    /// `object_key` must not have a leading slash. Forward slashes within the
    /// key are preserved; each path segment is individually percent-encoded.
    pub async fn read_object(&self, object_key: &str) -> Result<bytes::Bytes> {
        let (datetime, date) = utc_now();

        // Encode each key segment independently so interior slashes are kept.
        let encoded_key: String = object_key
            .split('/')
            .map(|seg| urlencoding::encode(seg).into_owned())
            .collect::<Vec<_>>()
            .join("/");

        let canonical_uri = format!("/{}/{}", self.config.bucket, encoded_key);
        let url = format!("{}{}", self.config.base_url, canonical_uri);
        let host = extract_host(&self.config.base_url)?;
        let method = self.config.method.to_uppercase();

        // SigV4 requires the payload hash in the request. Empty body for GET/HEAD.
        let payload_hash = sha256_hex(b"");

        // Canonical headers must be sorted (already are) and lowercase.
        // We sign: host, x-amz-content-sha256, x-amz-date.
        let canonical_headers = format!(
            "host:{}\nx-amz-content-sha256:{}\nx-amz-date:{}\n",
            host, payload_hash, datetime
        );
        let signed_headers = "host;x-amz-content-sha256;x-amz-date";

        // Step 1 – canonical request.
        let canonical_request = format!(
            "{}\n{}\n\n{}\n{}\n{}",
            method, canonical_uri, canonical_headers, signed_headers, payload_hash
        );

        // Step 2 – string to sign.
        let scope = format!("{}/{}/s3/aws4_request", date, self.config.region);
        let cr_hash = sha256_hex(canonical_request.as_bytes());
        let string_to_sign = format!("AWS4-HMAC-SHA256\n{}\n{}\n{}", datetime, scope, cr_hash);

        debug!("[s3] canonical_request:\n{}", canonical_request);
        debug!("[s3] string_to_sign:\n{}", string_to_sign);
        debug!("[s3] access_key_id: {}", self.config.access_key_id);
        debug!("[s3] secret_key len={} first8={}", self.config.secret_access_key.len(), &self.config.secret_access_key.chars().take(8).collect::<String>());

        // Steps 3 & 4 – signing key derivation + final signature.
        let signature = self.sign(&date, &string_to_sign);

        // Authorization header.
        let auth = format!(
            "AWS4-HMAC-SHA256 Credential={}/{}, SignedHeaders={}, Signature={}",
            self.config.access_key_id, scope, signed_headers, signature
        );

        let http_method = Method::from_bytes(method.as_bytes())
            .map_err(|_| anyhow!("invalid HTTP method: {}", method))?;

        let bytes = self
            .client
            .request(http_method, &url)
            .header("Host", &host)
            .header("x-amz-date", &datetime)
            .header("x-amz-content-sha256", &payload_hash)
            .header("Authorization", auth)
            .send()
            .await?
            .error_for_status()?
            .bytes()
            .await?;

        info!("[s3] {} {} → {} bytes", self.config.method, url, bytes.len());
        Ok(bytes)
    }

    /// Derive the SigV4 signing key chain and return the request signature.
    ///
    /// kSigning = HMAC(HMAC(HMAC(HMAC("AWS4"+secret, date), region), "s3"), "aws4_request")
    fn sign(&self, date: &str, string_to_sign: &str) -> String {
        let k_secret = format!("AWS4{}", self.config.secret_access_key);
        let k_date = hmac_sha256(k_secret.as_bytes(), date.as_bytes());
        let k_region = hmac_sha256(&k_date, self.config.region.as_bytes());
        let k_service = hmac_sha256(&k_region, b"s3");
        let k_signing = hmac_sha256(&k_service, b"aws4_request");
        to_hex(&hmac_sha256(&k_signing, string_to_sign.as_bytes()))
    }
}

// ─── Crypto (pure-Rust RustCrypto: hmac + sha2) ──────────────────────────────

fn sha256_hex(data: &[u8]) -> String {
    to_hex(&Sha256::digest(data))
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

// ─── UTC time (no chrono dep) ─────────────────────────────────────────────────

/// Returns `(datetime, date)` in the SigV4 wire formats:
///   datetime  "20240101T120000Z"
///   date      "20240101"
fn utc_now() -> (String, String) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock before Unix epoch")
        .as_secs();

    let (y, mo, d, h, mi, s) = civil_from_unix(secs);
    let date = format!("{:04}{:02}{:02}", y, mo, d);
    let datetime = format!("{}T{:02}{:02}{:02}Z", date, h, mi, s);
    (datetime, date)
}

/// Howard Hinnant's algorithm: Unix seconds → (year, month, day, hour, min, sec), UTC.
//  https://howardhinnant.github.io/date_algorithms.html

fn civil_from_unix(secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let tod = (secs % 86_400) as u32;
    let days = (secs / 86_400) as i64;

    // Civil date from day count (days since 1970-01-01).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let mo = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let y = if mo <= 2 { y + 1 } else { y };

    (y, mo, d, tod / 3_600, (tod % 3_600) / 60, tod % 60)
}

// ─── URL helpers ──────────────────────────────────────────────────────────────

/// Extract `host[:port]` from a URL like `"https://s3.amazonaws.com"` or
/// `"http://minio.local:9000"`.
fn extract_host(base_url: &str) -> Result<String> {
    let after_scheme = base_url
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(base_url);
    let host = after_scheme
        .split('/')
        .next()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| anyhow!("no host in base_url '{}'", base_url))?;
    Ok(host.to_string())
}
