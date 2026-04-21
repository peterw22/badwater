// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Tingou Wu
//
// src/dispatcher/gcs_plugin.rs
//
// GCS plugin: token-cached Google Cloud Storage client.
//
// Fetches short-lived OAuth2 tokens from the GCE metadata server and caches
// them with a 10-minute safety margin before expiry. All state is held inside
// `GcsPlugin`, which is cheaply cloneable (Arc-backed).

use std::sync::Arc;

use anyhow::Result;
use reqwest::Client;
use serde::Deserialize;
use tokio::sync::RwLock;
use tokio::time::{Duration, Instant};
use tracing::{info, warn};

const METADATA_TOKEN_URL: &str =
    "http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token";

const TOKEN_REFRESH_MARGIN_SECS: u64 = 600;

// ─── Internal types ──────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct MetadataTokenResponse {
    access_token: String,
    expires_in: u64,
    #[allow(dead_code)]
    token_type: String,
}

#[derive(Debug, Clone)]
struct CachedToken {
    token: String,
    expires_at: Instant,
}

impl CachedToken {
    fn is_valid(&self) -> bool {
        Instant::now() < self.expires_at
    }
}

// ─── Plugin ───────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct GcsPluginConfig {
    pub bucket: String,
}

#[derive(Clone)]
pub struct GcsPlugin {
    client: Client,
    token_cache: Arc<RwLock<Option<CachedToken>>>,
    pub config: GcsPluginConfig,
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

impl GcsPlugin {
    pub fn new(config: GcsPluginConfig) -> Self {
        Self {
            client: build_client(),
            token_cache: Arc::new(RwLock::new(None)),
            config,
        }
    }

    /// Fetches a GCS object and returns its raw bytes.
    pub async fn read_object(&self, object_path: &str) -> Result<bytes::Bytes> {
        let token = self.token().await?;
        let encoded = urlencoding::encode(object_path);
        let url = format!(
            "https://storage.googleapis.com/storage/v1/b/{}/o/{}?alt=media",
            self.config.bucket, encoded
        );

        let bytes = self
            .client
            .get(&url)
            .bearer_auth(&token)
            .send()
            .await?
            .error_for_status()?
            .bytes()
            .await?;

        Ok(bytes)
    }

    // ── Token management ────────────────────────────────────────────────────

    async fn token(&self) -> Result<String> {
        // Fast path: read lock — token still valid.
        {
            let cache = self.token_cache.read().await;
            if let Some(ref t) = *cache {
                if t.is_valid() {
                    return Ok(t.token.clone());
                }
            }
        }

        // Slow path: write lock — refresh, double-checked.
        let mut cache = self.token_cache.write().await;
        if let Some(ref t) = *cache {
            if t.is_valid() {
                return Ok(t.token.clone());
            }
        }

        let fresh = self.fetch_token().await?;
        let token = fresh.token.clone();
        *cache = Some(fresh);
        Ok(token)
    }

    async fn fetch_token(&self) -> Result<CachedToken> {
        let resp = self
            .client
            .get(METADATA_TOKEN_URL)
            .header("Metadata-Flavor", "Google")
            .send()
            .await?
            .error_for_status()?
            .json::<MetadataTokenResponse>()
            .await?;

        let ttl = resp.expires_in.saturating_sub(TOKEN_REFRESH_MARGIN_SECS);
        let expires_at = Instant::now() + Duration::from_secs(ttl);

        if ttl == 0 {
            warn!(
                "[gcs] token expires_in={} is very short, caching without margin",
                resp.expires_in
            );
        } else {
            info!(
                "[gcs] fetched token: expires_in={}s, caching for {}s",
                resp.expires_in, ttl
            );
        }

        Ok(CachedToken {
            token: resp.access_token,
            expires_at,
        })
    }
}
