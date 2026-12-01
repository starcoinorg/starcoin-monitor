// Copyright (c) The Starcoin Core Contributors
// SPDX-License-Identifier: Apache-2.0

//! Native bridge indexer health: a paused bridge (its security monitor pauses both chains on
//! an approval without a matching deposit) and indexing lag on either chain. The indexer once
//! sat on a dead ETH RPC for hours with nobody noticing; its own alerts only cover the bridge.

use super::bridge::BRIDGE_URL as INDEXER_URL;
use super::chain::{fetch_head, MAIN_RPC_URLS};
use super::rule::Finding;
use anyhow::{anyhow, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;

/// A different provider from the indexer's own (mevblocker), so one outage cannot hide itself.
const ETH_RPC_URL: &str = "https://eth.drpc.org";
/// ETH finalized moves in 32-block epochs; the indexer tracks it within one epoch.
const MAX_ETH_LAG_BLOCKS: u64 = 100;
/// About 20 minutes of Main blocks; measured lag 2026-12-01: 16-18.
const MAX_STC_LAG_BLOCKS: u64 = 300;
const TIMEOUT: Duration = Duration::from_secs(10);

pub const KEY_PAUSED: &str = "bridge paused";
pub const KEY_API: &str = "bridge indexer API";
pub const KEY_ETH: &str = "bridge indexer ETH";
pub const KEY_STC: &str = "bridge indexer Starcoin";

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
pub struct PauseStatus {
    pub eth_paused: bool,
    pub stc_paused: bool,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
pub struct Watermark {
    pub eth_watermark: u64,
    pub stc_watermark: u64,
}

/// What one pass found, split by how fast each part may page.
pub struct IndexerFindings {
    /// Alert at once: only a parsed `true` is a problem.
    pub paused: Vec<Finding>,
    /// Alert after a few bad passes: API reachability and lag.
    pub slow: Vec<Finding>,
}

pub fn pause_finding(s: &PauseStatus) -> Finding {
    let paused: Vec<&str> = [("ETH", s.eth_paused), ("Starcoin", s.stc_paused)]
        .iter()
        .filter(|(_, p)| *p)
        .map(|(c, _)| *c)
        .collect();
    Finding::new(
        KEY_PAUSED,
        (!paused.is_empty()).then(|| format!("PAUSED on {}", paused.join(" and "))),
        format!("eth_paused={} stc_paused={}", s.eth_paused, s.stc_paused),
    )
}

/// Lag of one chain's watermark behind that chain's head.
pub fn lag_finding(key: &str, watermark: u64, head: &Result<u64, String>, max_lag: u64) -> Finding {
    match head {
        Ok(h) => {
            let lag = h.saturating_sub(watermark);
            Finding::new(
                key,
                (lag > max_lag).then(|| format!("{lag} blocks behind (> {max_lag})")),
                format!("watermark={watermark} head={h}"),
            )
        }
        Err(e) => Finding::new(key, Some(format!("cannot read the chain head: {e}")), ""),
    }
}

/// One indexer read failure is one finding (KEY_API); the pause and lag findings it would
/// have produced are left out, so their alarms keep their state instead of fanning out.
pub fn findings(
    status: Result<PauseStatus, String>,
    wm: Result<Watermark, String>,
    eth_head: &Result<u64, String>,
    stc_head: &Result<u64, String>,
) -> IndexerFindings {
    let api_errors: Vec<String> = [status.as_ref().err(), wm.as_ref().err()]
        .into_iter()
        .flatten()
        .cloned()
        .collect();
    let mut slow = vec![Finding::new(
        KEY_API,
        (!api_errors.is_empty())
            .then(|| format!("cannot read the indexer: {}", api_errors.join("; "))),
        "",
    )];
    if let Ok(w) = wm {
        slow.push(lag_finding(
            KEY_ETH,
            w.eth_watermark,
            eth_head,
            MAX_ETH_LAG_BLOCKS,
        ));
        slow.push(lag_finding(
            KEY_STC,
            w.stc_watermark,
            stc_head,
            MAX_STC_LAG_BLOCKS,
        ));
    }
    IndexerFindings {
        paused: status.iter().map(pause_finding).collect(),
        slow,
    }
}

async fn get<T: serde::de::DeserializeOwned>(http: &reqwest::Client, path: &str) -> Result<T> {
    Ok(http
        .get(format!("{INDEXER_URL}{path}"))
        .timeout(TIMEOUT)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?)
}

async fn eth_finalized(http: &reqwest::Client) -> Result<u64> {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "eth_getBlockByNumber", "params": ["finalized", false]});
    let v: Value = http
        .post(ETH_RPC_URL)
        .timeout(TIMEOUT)
        .json(&body)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let n = v["result"]["number"]
        .as_str()
        .ok_or_else(|| anyhow!("no result.number in {v}"))?;
    Ok(u64::from_str_radix(n.trim_start_matches("0x"), 16)?)
}

async fn stc_head(http: &reqwest::Client) -> Result<u64> {
    let mut last = anyhow!("no Main RPC URL");
    for url in MAIN_RPC_URLS {
        match fetch_head(http, url).await {
            Ok(h) => return Ok(h.number),
            Err(e) => last = e,
        }
    }
    Err(last)
}

fn text<T>(r: Result<T>) -> Result<T, String> {
    r.map_err(|e| e.to_string())
}

pub async fn check(http: &reqwest::Client) -> IndexerFindings {
    let (status, wm, eth, stc) = futures::join!(
        get::<PauseStatus>(http, "/status"),
        get::<Watermark>(http, "/watermark"),
        eth_finalized(http),
        stc_head(http),
    );
    findings(text(status), text(wm), &text(eth), &text(stc))
}

#[cfg(test)]
mod tests {
    use super::*;

    const OK: PauseStatus = PauseStatus {
        eth_paused: false,
        stc_paused: false,
    };
    const WM: Watermark = Watermark {
        eth_watermark: 100,
        stc_watermark: 1000,
    };

    #[test]
    fn only_a_parsed_pause_is_a_pause() {
        let f = findings(Ok(OK), Ok(WM), &Ok(100), &Ok(1000));
        assert_eq!(f.paused[0].problem, None);
        let p = PauseStatus {
            stc_paused: true,
            ..OK
        };
        let f = findings(Ok(p), Ok(WM), &Ok(100), &Ok(1000));
        assert_eq!(f.paused[0].problem.as_deref(), Some("PAUSED on Starcoin"));
    }

    #[test]
    fn an_unreachable_indexer_is_one_slow_finding() {
        let f = findings(Err("timeout".into()), Err("timeout".into()), &Ok(1), &Ok(1));
        assert!(f.paused.is_empty());
        assert_eq!(f.slow.len(), 1);
        assert_eq!(f.slow[0].key, KEY_API);
        assert!(f.slow[0].problem.is_some());
    }

    #[test]
    fn status_without_both_flags_does_not_parse() {
        assert!(serde_json::from_str::<PauseStatus>(r#"{"eth_paused":false}"#).is_err());
        assert!(
            serde_json::from_str::<Watermark>(r#"{"eth_watermark":"1","stc_watermark":2}"#)
                .is_err()
        );
    }

    #[test]
    fn lag_over_the_limit_is_a_problem() {
        assert_eq!(lag_finding(KEY_ETH, 100, &Ok(200), 100).problem, None);
        let f = lag_finding(KEY_ETH, 100, &Ok(201), 100);
        assert_eq!(f.problem.as_deref(), Some("101 blocks behind (> 100)"));
        let f = lag_finding(KEY_STC, 100, &Err("down".into()), 300);
        assert!(f.problem.unwrap().contains("chain head"));
    }
}
