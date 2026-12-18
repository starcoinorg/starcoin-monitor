// Copyright (c) The Starcoin Core Contributors
// SPDX-License-Identifier: Apache-2.0

//! Read-only Kubernetes API client using the pod's service account.

use anyhow::{Context, Result};

const K8S_API: &str = "https://kubernetes.default.svc";
const SA_DIR: &str = "/var/run/secrets/kubernetes.io/serviceaccount";

pub struct Kube {
    http: reqwest::Client,
}

impl Kube {
    pub fn in_cluster() -> Result<Self> {
        let ca = std::fs::read(format!("{SA_DIR}/ca.crt")).context("read service account CA")?;
        let http = reqwest::Client::builder()
            .add_root_certificate(reqwest::Certificate::from_pem(&ca)?)
            .timeout(std::time::Duration::from_secs(20))
            .build()?;
        Ok(Self { http })
    }

    pub async fn get<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T> {
        // The projected token rotates; read it for every request.
        let token = std::fs::read_to_string(format!("{SA_DIR}/token"))
            .context("read service account token")?;
        let resp = self
            .http
            .get(format!("{K8S_API}{path}"))
            .bearer_auth(token.trim())
            .send()
            .await
            .with_context(|| format!("GET {path}"))?;
        Ok(resp.error_for_status()?.json().await?)
    }

    /// Streaming plain-text GET for pod logs: retains at most `max_line_bytes` per line
    /// and `max_total_bytes` total retained output, discarding long line tails on the fly
    /// so multi-megabyte request bodies (e.g. rpc-proxy 502 logs) can never OOM the pod.
    pub async fn get_bounded_logs(
        &self,
        path: &str,
        max_line_bytes: usize,
        max_total_bytes: usize,
    ) -> Result<String> {
        const MAX_RAW_STREAM_BYTES: usize = 32 * 1024 * 1024;
        let token = std::fs::read_to_string(format!("{SA_DIR}/token"))
            .context("read service account token")?;
        let mut resp = self
            .http
            .get(format!("{K8S_API}{path}"))
            .bearer_auth(token.trim())
            .send()
            .await
            .with_context(|| format!("GET {path}"))?
            .error_for_status()?;

        let mut out = String::new();
        let mut cur_line: Vec<u8> = Vec::with_capacity(max_line_bytes.min(1024));
        let mut skipping_tail = false;
        let mut raw_seen = 0usize;

        while let Some(chunk) = resp.chunk().await? {
            raw_seen = raw_seen.saturating_add(chunk.len());
            for &b in chunk.iter() {
                if b == b'\n' {
                    if !cur_line.is_empty() {
                        let line = String::from_utf8_lossy(&cur_line);
                        if out.len() + line.len() + 1 > max_total_bytes {
                            return Ok(out);
                        }
                        out.push_str(&line);
                        out.push('\n');
                        cur_line.clear();
                    }
                    skipping_tail = false;
                } else if !skipping_tail {
                    if cur_line.len() < max_line_bytes {
                        cur_line.push(b);
                    } else {
                        skipping_tail = true;
                    }
                }
            }
            if raw_seen >= MAX_RAW_STREAM_BYTES {
                break;
            }
        }
        if !cur_line.is_empty() {
            let line = String::from_utf8_lossy(&cur_line);
            if out.len() + line.len() <= max_total_bytes {
                out.push_str(&line);
            }
        }
        Ok(out)
    }
}
