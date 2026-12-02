// Copyright (c) The Starcoin Core Contributors
// SPDX-License-Identifier: Apache-2.0

//! Public availability as users see it: each public site and API through Cloudflare, the
//! public RPC, and the number of ASIC miners online. Pod checks cannot see an edge
//! misconfiguration, a DNS or load balancer problem, or a backend whose database is gone.
//! All endpoints are probed concurrently and reported as one finding, so a Cloudflare blip
//! is one alert, not twenty. The cluster's egress to Cloudflare is itself flaky (2026-12-02:
//! about 1 in 5 connections from a seed-pool node stalled in the TLS handshake on a 160 ms
//! route, while users and the origin were fine), so transport errors get ATTEMPTS tries (an
//! HTTP status is never retried) and a URL only counts as down after FAILED_PASSES bad
//! passes in a row.

use super::rule::Finding;
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::{collections::HashMap, time::Duration};
use tracing::warn;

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
const ATTEMPTS: u32 = 3;
const FAILED_PASSES: u32 = 3;

pub const KEY_ENDPOINTS: &str = "public endpoints";
pub const KEY_MINERS: &str = "miners online";

/// One probe result: the target and its failure reason, None when healthy.
#[derive(Debug, Clone, PartialEq)]
pub struct Probe {
    pub target: String,
    pub failure: Option<String>,
}

/// The two findings of one pass.
pub struct EndpointFindings {
    pub endpoints: Finding,
    pub miners: Finding,
}

/// Consecutive failed passes per target.
#[derive(Default)]
pub struct Endpoints {
    failed_passes: HashMap<String, u32>,
}

impl Endpoints {
    /// One finding for all probes, listing targets down for FAILED_PASSES passes in a row.
    pub fn finding(&mut self, probes: Vec<Probe>) -> Finding {
        let probed = probes.len();
        let mut down = vec![];
        for Probe { target, failure } in probes {
            let n = self.failed_passes.entry(target.clone()).or_default();
            match failure {
                None => *n = 0,
                Some(reason) => {
                    *n += 1;
                    warn!("alerts | endpoint {target} failed pass {n}/{FAILED_PASSES}: {reason}");
                    if *n >= FAILED_PASSES {
                        down.push(format!("{target}: {reason}"));
                    }
                }
            }
        }
        Finding::new(
            KEY_ENDPOINTS,
            (!down.is_empty()).then(|| format!("{} of {probed} failing", down.len())),
            down.join("\n"),
        )
    }

    pub async fn check(&mut self, http: &reqwest::Client) -> EndpointFindings {
        let urls = futures::future::join_all(URLS.iter().map(|u| probe(http, u)));
        let (urls, rpc, miners) = futures::join!(urls, public_rpc(http), miners_online(http));
        let probes: Vec<Probe> = urls.into_iter().chain([rpc]).collect();
        EndpointFindings {
            endpoints: self.finding(probes),
            miners: miners_finding(&miners.map_err(|e| e.to_string())),
        }
    }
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

fn target(url: &str) -> String {
    url.trim_start_matches("https://").to_owned()
}

/// Sends a request up to ATTEMPTS times, retrying only transport errors (the flaky
/// egress); an HTTP status from the server is returned as is.
async fn send(build: impl Fn() -> reqwest::RequestBuilder) -> reqwest::Result<reqwest::Response> {
    let mut attempt = 1;
    loop {
        match build().timeout(TIMEOUT).send().await {
            Err(e) if attempt < ATTEMPTS => {
                warn!("alerts | endpoint attempt {attempt} failed, retrying: {e}");
                attempt += 1;
            }
            other => return other,
        }
    }
}

async fn probe(http: &reqwest::Client, url: &'static str) -> Probe {
    let failure = match send(|| http.get(url)).await {
        Ok(r) if r.status().as_u16() == 200 => None,
        Ok(r) => Some(format!("HTTP {}", r.status().as_u16())),
        Err(e) => Some(e.to_string()),
    };
    Probe {
        target: target(url),
        failure,
    }
}

async fn public_rpc(http: &reqwest::Client) -> Probe {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "chain.id", "params": []});
    let answer: Result<Value> = async {
        Ok(send(|| http.post(PUBLIC_RPC_URL).json(&body))
            .await?
            .error_for_status()?
            .json()
            .await?)
    }
    .await;
    let failure = match answer {
        Ok(v) if v["result"]["name"] == "main" => None,
        Ok(v) => Some(format!("unexpected chain.id answer {v}")),
        Err(e) => Some(e.to_string()),
    };
    Probe {
        target: target(PUBLIC_RPC_URL),
        failure,
    }
}

async fn miners_online(http: &reqwest::Client) -> Result<u64> {
    let v: Value = send(|| http.get(POOL_SUMMARY_URL))
        .await?
        .error_for_status()?
        .json()
        .await?;
    v["miners_online"]
        .as_u64()
        .ok_or_else(|| anyhow!("no miners_online in {v}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pass(e: &mut Endpoints, a: Option<&str>, b: Option<&str>) -> Finding {
        let p = |t: &str, f: Option<&str>| Probe {
            target: t.into(),
            failure: f.map(String::from),
        };
        e.finding(vec![p("a/x", a), p("b/", b)])
    }

    #[test]
    fn a_url_is_down_after_three_bad_passes_in_a_row() {
        let mut e = Endpoints::default();
        assert_eq!(pass(&mut e, Some("timeout"), None).problem, None);
        assert_eq!(pass(&mut e, Some("timeout"), None).problem, None);
        let f = pass(&mut e, Some("HTTP 502"), None);
        assert_eq!(f.key, KEY_ENDPOINTS);
        assert_eq!(f.problem.as_deref(), Some("1 of 2 failing"));
        assert_eq!(f.detail, "a/x: HTTP 502");
        assert_eq!(pass(&mut e, None, None).problem, None);
    }

    #[test]
    fn flapping_across_urls_does_not_add_up() {
        let mut e = Endpoints::default();
        for _ in 0..5 {
            assert_eq!(pass(&mut e, Some("timeout"), None).problem, None);
            assert_eq!(pass(&mut e, None, Some("timeout")).problem, None);
        }
    }

    #[test]
    fn too_few_miners_is_a_problem() {
        assert_eq!(miners_finding(&Ok(49)).problem, None);
        assert!(miners_finding(&Ok(3)).problem.unwrap().contains("3 miners"));
        assert!(miners_finding(&Err("down".into())).problem.is_some());
    }
}
