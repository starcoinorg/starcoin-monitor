// Copyright (c) The Starcoin Core Contributors
// SPDX-License-Identifier: Apache-2.0

//! Active-attack log watchers for Mainnet seeds (`rpc-security`) and Native Bridge signers
//! (`bridge-probes`). Uses `tailLines` (newest-first bounded fetch) and single-key aggregation so
//! log floods can never blind alerts, OOM the monitor, or spam Telegram.

use super::kube::Kube;
use super::rule::Finding;
use std::collections::{BTreeMap, BTreeSet};

const WINDOW_SECS: u64 = 600;
const SEED_TAIL_LINES: u64 = 5000;
const PROXY_TAIL_LINES: u64 = 200;
const BRIDGE_TAIL_LINES: u64 = 500;
const SEED_MAX_LINE_BYTES: usize = 2048;
const SEED_MAX_TOTAL_BYTES: usize = 4 * 1024 * 1024;
/// In rpc-proxy's log_format, `time`, `client`, `lb_peer`, `status`, `upstream`, `seconds`,
/// and `bytes` all appear well before `"body"`, so 512 bytes captures everything needed
/// while discarding multi-megabyte request bodies on the fly.
const PROXY_MAX_LINE_BYTES: usize = 512;
const PROXY_MAX_TOTAL_BYTES: usize = 128 * 1024;
const BRIDGE_MAX_LINE_BYTES: usize = 2048;
const BRIDGE_MAX_TOTAL_BYTES: usize = 1024 * 1024;

const SEED_NAMESPACE: &str = "starcoin-main";
const SEED_PODS: [&str; 2] = ["starcoin-0", "starcoin-1"];
const CONTRACT_INTERNAL_ERR_MIN: usize = 10;
const PROXY_503_BURST_MIN: usize = 5;

const BRIDGE_NAMESPACE: &str = "starcoin-native-bridge";
const BRIDGE_CONTAINER: &str = "starcoin-bridge";
const BRIDGE_PODS: [&str; 3] = [
    "starcoin-bridge-main-main-0",
    "starcoin-bridge-main-main-1",
    "starcoin-bridge-main-main-2",
];
/// Canonical `[Handler] ❌` lines emit once per failed sign request; 5+ in 10 min indicates probing.
const BRIDGE_PROBE_MIN: usize = 5;

const RPC_KEY: &str = "rpc-security";
const BRIDGE_PROBES_KEY: &str = "bridge-probes";
const LOG_READ_KEY: &str = "security-log-read";

pub struct SecurityFindings {
    /// `None` if all seed log fetches failed (preserves existing alarm state instead of flapping).
    pub rpc: Option<Finding>,
    /// `None` if all bridge log fetches failed.
    pub bridge_probes: Option<Finding>,
    /// Separate health finding so RBAC 403s or persistent kube log read failures are never silent.
    pub log_read: Finding,
}

#[derive(Default)]
struct RpcHits {
    contained_panics: usize,
    contract_internal_errors: usize,
    proxy_5xx: usize,
    proxy_503: usize,
    proxy_clients: BTreeSet<String>,
    proxy_503_clients: BTreeSet<String>,
}

fn sanitize_inline(s: &str, max_chars: usize) -> String {
    s.chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .take(max_chars)
        .collect()
}

fn scan_seed_logs(logs: &str, hits: &mut RpcHits) {
    for line in logs.lines() {
        if line.contains("validating submitted bytecode panicked") {
            hits.contained_panics += 1;
        } else if line.contains("rpc_call")
            && line.contains("\t-32603\t")
            && (line.contains("\tcontract.dry_run")
                || line.contains("\tcontract.call"))
        {
            hits.contract_internal_errors += 1;
        }
    }
}

/// Extract a string field from a JSON or nginx `escape=json` (potentially non-UTF-8 `\xNN`) line.
fn extract_json_string_field(line: &str, field: &str) -> Option<String> {
    let needle = format!("\"{field}\":\"");
    let start = line.find(&needle)? + needle.len();
    let rest = &line[start..];
    let end = rest.find('"')?;
    let val = &rest[..end];
    if val.is_empty() {
        None
    } else {
        Some(sanitize_inline(val, 48))
    }
}

/// Extract an unsigned integer field from a JSON or truncated/binary nginx `escape=json` line.
fn extract_json_u64_field(line: &str, field: &str) -> Option<u64> {
    let needle = format!("\"{field}\":");
    let start = line.find(&needle)? + needle.len();
    let digits: String = line[start..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

fn record_proxy_status(hits: &mut RpcHits, status: u64, client: Option<String>) {
    if status < 500 {
        return;
    }
    if status == 503 {
        // Isolated 503s (e.g. stray port scanners) are ignored until PROXY_503_BURST_MIN,
        // while still alerting on 503 floods that could otherwise evict 502/504 lines.
        hits.proxy_503 += 1;
        if let Some(c) = client {
            if hits.proxy_503_clients.len() < 5 {
                hits.proxy_503_clients.insert(c);
            }
        }
        return;
    }
    hits.proxy_5xx += 1;
    if let Some(c) = client {
        if hits.proxy_clients.len() < 5 {
            hits.proxy_clients.insert(c);
        }
    }
}

fn scan_proxy_logs(logs: &str, hits: &mut RpcHits) {
    for line in logs.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
            let status = v["status"].as_u64().unwrap_or(0);
            let client = v["client"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(|s| sanitize_inline(s, 48));
            record_proxy_status(hits, status, client);
        } else if trimmed.starts_with("{\"time\":") {
            // Fallback for binary or >512B truncated POST bodies where nginx escape=json
            // emits `\xNN` or the line is cut mid-body.
            let Some(status) = extract_json_u64_field(trimmed, "status") else {
                continue;
            };
            let client = extract_json_string_field(trimmed, "client");
            record_proxy_status(hits, status, client);
        }
    }
}

fn rpc_finding_from_hits(hits: &RpcHits) -> Finding {
    let contract_burst = hits.contract_internal_errors >= CONTRACT_INTERNAL_ERR_MIN;
    let proxy_503_burst = hits.proxy_503 >= PROXY_503_BURST_MIN;
    let triggered =
        hits.contained_panics > 0 || hits.proxy_5xx > 0 || proxy_503_burst || contract_burst;
    if !triggered {
        return Finding::new(
            RPC_KEY,
            None,
            format!(
                "no RPC security events in last 10 min (contract_err={} proxy_503={})",
                hits.contract_internal_errors, hits.proxy_503
            ),
        );
    }
    let mut parts = Vec::new();
    if hits.contained_panics > 0 {
        parts.push(format!("contained_panics={}", hits.contained_panics));
    }
    if contract_burst {
        parts.push(format!(
            "contract_internal_errors={}",
            hits.contract_internal_errors
        ));
    }
    if hits.proxy_5xx > 0 {
        parts.push(format!("proxy_5xx={}", hits.proxy_5xx));
    }
    if proxy_503_burst {
        parts.push(format!("proxy_503={}", hits.proxy_503));
    }
    let mut merged_clients = hits.proxy_clients.clone();
    if proxy_503_burst {
        for c in &hits.proxy_503_clients {
            if merged_clients.len() >= 5 {
                break;
            }
            merged_clients.insert(c.clone());
        }
    }
    let clients = if merged_clients.is_empty() {
        String::new()
    } else {
        format!(
            " clients=[{}]",
            merged_clients.into_iter().collect::<Vec<_>>().join(", ")
        )
    };
    let total = hits.contained_panics
        + hits.proxy_5xx
        + usize::from(proxy_503_burst) * hits.proxy_503
        + usize::from(contract_burst) * hits.contract_internal_errors;
    Finding::new(
        RPC_KEY,
        Some(format!("{total} RPC security event(s) in last 10 min")),
        format!("{}{}", parts.join(" "), clients),
    )
}

/// Counts canonical `[Handler] ❌` lines (emitted exactly once per failed bridge sign request).
fn count_bridge_probe_errors(logs: &str) -> usize {
    logs.lines()
        .filter(|line| {
            line.contains("[Handler] ❌")
                && (line.contains("NoBridgeEventsInTxPosition")
                    || line.contains("cannot find txn info")
                    || line.contains("BridgeEventInUnrecognizedEthContract"))
        })
        .count()
}

fn bridge_probes_finding(per_pod: &BTreeMap<String, usize>) -> Finding {
    let total: usize = per_pod.values().sum();
    if total < BRIDGE_PROBE_MIN {
        return Finding::new(
            BRIDGE_PROBES_KEY,
            None,
            format!("invalid_sign_probes={total} in last 10 min"),
        );
    }
    let detail = per_pod
        .iter()
        .filter(|(_, &n)| n > 0)
        .map(|(pod, n)| format!("{pod}={n}"))
        .collect::<Vec<_>>()
        .join(" ");
    Finding::new(
        BRIDGE_PROBES_KEY,
        Some(format!(
            "{total} invalid bridge sign probes in last 10 min"
        )),
        detail,
    )
}

pub async fn check(kube: &Option<Kube>) -> SecurityFindings {
    let Some(k) = kube else {
        return SecurityFindings {
            rpc: None,
            bridge_probes: None,
            log_read: Finding::new(LOG_READ_KEY, Some("not running in Kubernetes".into()), ""),
        };
    };

    let mut errors: Vec<String> = Vec::new();

    let mut hits = RpcHits::default();
    let mut rpc_ok = 0usize;
    for pod in SEED_PODS {
        let starcoin_path = format!(
            "/api/v1/namespaces/{SEED_NAMESPACE}/pods/{pod}/log?container=starcoin&sinceSeconds={WINDOW_SECS}&tailLines={SEED_TAIL_LINES}"
        );
        match k
            .get_bounded_logs(&starcoin_path, SEED_MAX_LINE_BYTES, SEED_MAX_TOTAL_BYTES)
            .await
        {
            Ok(logs) => {
                rpc_ok += 1;
                scan_seed_logs(&logs, &mut hits);
            }
            Err(e) => errors.push(format!("{pod}/starcoin: {e}")),
        }
        let proxy_path = format!(
            "/api/v1/namespaces/{SEED_NAMESPACE}/pods/{pod}/log?container=rpc-proxy&sinceSeconds={WINDOW_SECS}&tailLines={PROXY_TAIL_LINES}"
        );
        match k
            .get_bounded_logs(&proxy_path, PROXY_MAX_LINE_BYTES, PROXY_MAX_TOTAL_BYTES)
            .await
        {
            Ok(logs) => {
                rpc_ok += 1;
                scan_proxy_logs(&logs, &mut hits);
            }
            Err(e) => errors.push(format!("{pod}/rpc-proxy: {e}")),
        }
    }

    let mut per_pod = BTreeMap::new();
    let mut bridge_ok = 0usize;
    for pod in BRIDGE_PODS {
        let path = format!(
            "/api/v1/namespaces/{BRIDGE_NAMESPACE}/pods/{pod}/log?container={BRIDGE_CONTAINER}&sinceSeconds={WINDOW_SECS}&tailLines={BRIDGE_TAIL_LINES}"
        );
        match k
            .get_bounded_logs(&path, BRIDGE_MAX_LINE_BYTES, BRIDGE_MAX_TOTAL_BYTES)
            .await
        {
            Ok(logs) => {
                bridge_ok += 1;
                per_pod.insert(pod.to_owned(), count_bridge_probe_errors(&logs));
            }
            Err(e) => errors.push(format!("{pod}: {e}")),
        }
    }

    let log_read = if errors.is_empty() {
        Finding::new(
            LOG_READ_KEY,
            None,
            format!("seed_reads={rpc_ok}/4 bridge_reads={bridge_ok}/3"),
        )
    } else {
        let sample: String = errors
            .iter()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .join("; ");
        Finding::new(
            LOG_READ_KEY,
            Some(format!("{} security log read(s) failed", errors.len())),
            sanitize_inline(&sample, 240),
        )
    };

    let rpc_finding = rpc_finding_from_hits(&hits);
    let bridge_finding = bridge_probes_finding(&per_pod);
    SecurityFindings {
        // Only emit a healthy recovery when ALL seed/proxy reads succeeded; always emit real problems.
        rpc: (rpc_finding.problem.is_some() || rpc_ok == SEED_PODS.len() * 2).then_some(rpc_finding),
        bridge_probes: (bridge_finding.problem.is_some() || bridge_ok == BRIDGE_PODS.len())
            .then_some(bridge_finding),
        log_read,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_contained_panics_contract_err_burst_and_binary_proxy_5xx() {
        let mut hits = RpcHits::default();
        let mut seed_logs = String::from(
            "2026-12-18 ERROR [VM] validating submitted bytecode panicked: index out of bounds\n",
        );
        for _ in 0..10 {
            seed_logs.push_str(
                "2026-12-18 INFO rpc_call\t1\t1.2.3.4\tmethod\tcontract.dry_run_raw\t-32603\t10000\t\n",
            );
        }
        // Includes both valid JSON and nginx escape=json binary `\xFF` line.
        let proxy_logs = concat!(
            r#"{"time":"2026-12-18T15:14:41Z","client":"69.33.182.251","status":502,"body":"{}"}"#,
            "\n",
            r#"{"time":"2026-12-18T15:15:06Z","client":"216.144.233.21","status":502,"body":"\xFF\xFE"}"#,
        );
        scan_seed_logs(&seed_logs, &mut hits);
        scan_proxy_logs(proxy_logs, &mut hits);
        let f = rpc_finding_from_hits(&hits);
        assert!(f.problem.unwrap().contains("13 RPC security event"));
        assert!(f.detail.contains("contained_panics=1"));
        assert!(f.detail.contains("contract_internal_errors=10"));
        assert!(f.detail.contains("proxy_5xx=2"));
        assert!(f.detail.contains("69.33.182.251"));
        assert!(f.detail.contains("216.144.233.21"));
    }

    #[test]
    fn clean_rpc_logs_and_small_contract_errors_do_not_alert() {
        let mut hits = RpcHits::default();
        let seed_logs =
            "2026-12-18 INFO rpc_call\t1\t1.2.3.4\tmethod\tcontract.call\t-32603\t10\t\n";
        scan_seed_logs(seed_logs, &mut hits);
        assert_eq!(rpc_finding_from_hits(&hits).problem, None);
    }

    #[test]
    fn proxy_503_requires_burst_and_isolates_subthreshold_clients() {
        let mut hits = RpcHits::default();
        // Isolated 503s (including empty-body scanner, truncated >512B, and binary fallback)
        // below PROXY_503_BURST_MIN do not alert.
        let subthreshold_503s = concat!(
            r#"{"time":"2026-12-18T20:27:33+00:00","client":"172.237.88.137","lb_peer":"172.237.88.137","status":503,"upstream":"503","seconds":0.000,"bytes":161,"body":""}"#,
            "\n",
            r#"{"time":"2026-12-18T20:27:33+00:00","client":"10.0.0.9","status":503,"body":"{\"method\":\"node.info\"}"}"#,
            "\n",
            r#"{"time":"2026-12-18T20:27:33+00:00","client":"10.0.0.9","status":503,"body":"\xFF\xFE"}"#,
            "\n",
            r#"{"time":"2026-12-18T20:27:33+00:00","client":"10.0.0.9","status":503,"body":"truncated-line-without-closing-quote"#,
            "\n",
        );
        scan_proxy_logs(subthreshold_503s, &mut hits);
        assert_eq!(rpc_finding_from_hits(&hits).problem, None);

        // Unrelated alert while proxy_503 < 5 must not leak sub-threshold 503 clients.
        let mut with_panic = RpcHits {
            contained_panics: 1,
            proxy_503: hits.proxy_503,
            proxy_503_clients: hits.proxy_503_clients.clone(),
            ..Default::default()
        };
        let panic_only = rpc_finding_from_hits(&with_panic);
        assert!(panic_only.problem.is_some());
        assert!(!panic_only.detail.contains("172.237.88.137"));
        assert!(!panic_only.detail.contains("10.0.0.9"));
        assert!(!panic_only.detail.contains("proxy_503"));

        // 5th 503 crosses PROXY_503_BURST_MIN and alerts with client IPs.
        scan_proxy_logs(
            r#"{"time":"2026-12-18T20:27:34+00:00","client":"10.0.0.9","status":503,"body":""}"#,
            &mut hits,
        );
        let f = rpc_finding_from_hits(&hits);
        assert!(f.problem.unwrap().contains("5 RPC security event"));
        assert!(f.detail.contains("proxy_503=5"));
        assert!(f.detail.contains("172.237.88.137"));
        assert!(f.detail.contains("10.0.0.9"));

        // Ensure with_panic is also clean when merged.
        with_panic.proxy_503 = 5;
        let merged = rpc_finding_from_hits(&with_panic);
        assert!(merged.detail.contains("contained_panics=1"));
        assert!(merged.detail.contains("proxy_503=5"));
    }

    #[test]
    fn proxy_502_and_504_alert_immediately_even_with_empty_body() {
        for status in [502u64, 504u64] {
            let mut hits = RpcHits::default();
            let line = format!(
                r#"{{"time":"2026-12-18T20:27:33+00:00","client":"1.2.3.4","status":{status},"body":""}}"#
            );
            scan_proxy_logs(&line, &mut hits);
            let f = rpc_finding_from_hits(&hits);
            assert!(f.problem.is_some(), "status {status} should alert");
            assert!(f.detail.contains("proxy_5xx=1"));
            assert!(f.detail.contains("1.2.3.4"));
        }
    }

    #[test]
    fn bridge_probe_counts_canonical_handler_lines_only() {
        // 1 failed request emits 3 lines, only 1 has `[Handler] ❌`.
        let one_req = "\
ERROR [StarcoinClient] ❌ RPC error: cannot find txn info of txn 0x0001
WARN [StarcoinVerifier] ❌ failed: cannot find txn info
WARN [Handler] ❌ Starcoin signature request failed: error=cannot find txn info
";
        assert_eq!(count_bridge_probe_errors(one_req), 1);

        let mut m = BTreeMap::new();
        m.insert("starcoin-bridge-main-main-0".into(), 4);
        assert_eq!(bridge_probes_finding(&m).problem, None);
        m.insert("starcoin-bridge-main-main-1".into(), 1);
        let f = bridge_probes_finding(&m);
        assert!(f.problem.unwrap().contains("5 invalid bridge sign probes"));
        assert!(f.detail.contains("starcoin-bridge-main-main-0=4"));
    }
}
