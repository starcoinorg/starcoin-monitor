// Copyright (c) The Starcoin Core Contributors
// SPDX-License-Identifier: Apache-2.0

//! Public availability as users see it: each public site and API through Cloudflare, the
//! public RPC, and the number of ASIC miners online. Pod checks cannot see an edge
//! misconfiguration, a DNS or load balancer problem, or a backend whose database is gone.
//! All endpoints are probed concurrently and reported as one finding, so a Cloudflare blip
//! is one alert, not twenty.

use super::rule::Finding;
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::time::Duration;

/// Same list as the operator acceptance script; every URL answers 200 when healthy.
/// The pool summary is probed by the miners check.
const URLS: [&str; 18] = [
    "https://stcscan.io/",
    "https://stcscan.io/main/blocks/height/1",
    "https://api.stcscan.io/v2/block/main/start_height/",
    "https://main-pool.starcoin.org/",
    "https://main-pool.starcoin.org/healthz",
    "https://swap-api.starcoin.org/main/v1/liquidityPools",
    "https://swap-api.starswap.xyz/main/v1/tokens",
    "https://info-api.starswap.xyz/swap/stats/main/page/1",
    "https://poll-api.starcoin.org/v1/polls/page/main?page=1",
    "https://bridge-node0.starswap.xyz/ping",
    "https://bridge-node1.starswap.xyz/ping",
    "https://bridge-node2.starswap.xyz/ping",
    "https://bridge-indexer-monitor.starswap.xyz/health",
    "https://bridge.starswap.xyz/",
    "https://starswap.xyz/",
    "https://app.starswap.xyz/",
    "https://info.starswap.xyz/",
    "https://poll.starcoin.org/",
];
const PUBLIC_RPC_URL: &str = "https://main-seed.starcoin.org";
const POOL_SUMMARY_URL: &str = "https://main-pool.starcoin.org/v1/mining/pool-summary";
/// 43-58 ASIC miners were online through 2026-11.
const MIN_MINERS_ONLINE: u64 = 20;
const TIMEOUT: Duration = Duration::from_secs(10);

pub const KEY_ENDPOINTS: &str = "public endpoints";
pub const KEY_MINERS: &str = "miners online";

/// One finding for all probes: each failure is "<target>: <reason>".
pub fn endpoints_finding(failures: &[String], probed: usize) -> Finding {
    Finding::new(
        KEY_ENDPOINTS,
        (!failures.is_empty()).then(|| format!("{} of {probed} failing", failures.len())),
        failures.join("\n"),
    )
}

pub fn miners_finding(online: &Result<u64, String>) -> Finding {
    match online {
        Ok(n) => Finding::new(
            KEY_MINERS,
            (*n < MIN_MINERS_ONLINE).then(|| format!("{n} miners online (< {MIN_MINERS_ONLINE})")),
            format!("{n} online"),
        ),
        Err(e) => Finding::new(
            KEY_MINERS,
            Some(format!("cannot read pool summary: {e}")),
            "",
        ),
    }
}

/// The failure line for one URL, or None when it answered 200.
async fn probe(http: &reqwest::Client, url: &'static str) -> Option<String> {
    let target = url.trim_start_matches("https://");
    match http.get(url).timeout(TIMEOUT).send().await {
        Ok(r) if r.status().as_u16() == 200 => None,
        Ok(r) => Some(format!("{target}: HTTP {}", r.status().as_u16())),
        Err(e) => Some(format!("{target}: {e}")),
    }
}

async fn public_rpc(http: &reqwest::Client) -> Option<String> {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "chain.id", "params": []});
    let answer: Result<Value> = async {
        Ok(http
            .post(PUBLIC_RPC_URL)
            .timeout(TIMEOUT)
            .json(&body)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    }
    .await;
    let target = PUBLIC_RPC_URL.trim_start_matches("https://");
    match answer {
        Ok(v) if v["result"]["name"] == "main" => None,
        Ok(v) => Some(format!("{target}: unexpected chain.id answer {v}")),
        Err(e) => Some(format!("{target}: {e}")),
    }
}

async fn miners_online(http: &reqwest::Client) -> Result<u64> {
    let v: Value = http
        .get(POOL_SUMMARY_URL)
        .timeout(TIMEOUT)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    v["miners_online"]
        .as_u64()
        .ok_or_else(|| anyhow!("no miners_online in {v}"))
}

pub async fn check(http: &reqwest::Client) -> Vec<Finding> {
    let urls = futures::future::join_all(URLS.iter().map(|u| probe(http, u)));
    let (urls, rpc, miners) = futures::join!(urls, public_rpc(http), miners_online(http));
    let failures: Vec<String> = urls.into_iter().chain([rpc]).flatten().collect();
    vec![
        endpoints_finding(&failures, URLS.len() + 1),
        miners_finding(&miners.map_err(|e| e.to_string())),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failures_are_one_finding() {
        assert_eq!(endpoints_finding(&[], 19).problem, None);
        let f = endpoints_finding(&["a/x: HTTP 403".into(), "b/: timeout".into()], 19);
        assert_eq!(f.key, KEY_ENDPOINTS);
        assert_eq!(f.problem.as_deref(), Some("2 of 19 failing"));
        assert_eq!(f.detail, "a/x: HTTP 403\nb/: timeout");
    }

    #[test]
    fn too_few_miners_is_a_problem() {
        assert_eq!(miners_finding(&Ok(49)).problem, None);
        assert!(miners_finding(&Ok(3)).problem.unwrap().contains("3 miners"));
        assert!(miners_finding(&Err("down".into())).problem.is_some());
    }
}
