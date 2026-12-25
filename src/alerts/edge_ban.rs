// Copyright (c) The Starcoin Core Contributors
// SPDX-License-Identifier: Apache-2.0

//! web-entry/deploy/edge-ban (bans scanner IPs at the origin and syncs them to rpc-proxy):
//! 1. Health (`edge-ban`): heartbeat every 10 cycles (~10 min), failed/refused cycles, and
//!    RPC ban sync errors (`rpc_ban_sync_error`).
//! 2. Targeted attack detection (`edge-ban-targeted`): alerts when Starcoin-specific hosts,
//!    exploit/injection probe payloads (`probe > 0`), multi-path route enumeration
//!    (`distinct_denied >= 4`), poll-api auth brute-forcing, or known forged scanner UAs
//!    trigger bans or early `would_ban` warnings, filtering out generic single-hit internet
//!    scanner noise (WordPress/PHP/.env/swagger/actuator).

use super::kube::Kube;
use super::pods::{Pod, PodList};
use super::rule::{Finding, UnixSecs};
use std::collections::BTreeMap;

const NAMESPACE: &str = "web-entry";
const APP: &str = "edge-ban";
const WINDOW_SECS: u64 = 1200;
const TARGETED_WINDOW_SECS: u64 = 600;
const TAIL_LINES: u64 = 2000;
const KEY: &str = "edge-ban";
const TARGETED_KEY: &str = "edge-ban-targeted";
const MAX_SAMPLES: usize = 3;

pub struct EdgeBanFindings {
    pub health: Finding,
    /// `None` when logs could not be fetched, so transient kube errors never reset active alarm state.
    pub targeted: Option<Finding>,
}

/// The edge-ban pod whose logs to read: running and not being deleted.
fn live_pod(pods: &PodList) -> Option<&Pod> {
    pods.items.iter().find(|p| {
        p.metadata.namespace == NAMESPACE
            && p.metadata.labels.get("app").map(String::as_str) == Some(APP)
            && p.metadata.deletion_timestamp.is_none()
            && p.status.phase == "Running"
    })
}

fn sanitize_inline(s: &str, max_chars: usize) -> String {
    s.chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .take(max_chars)
        .collect()
}

fn is_generic_noise_uri(uri: &str) -> bool {
    let path = uri.split('?').next().unwrap_or(uri);
    let lower = path.to_ascii_lowercase();
    [
        "wp-admin",
        "wp-content",
        "wp-includes",
        "wp-login",
        "wordpress",
        "xmlrpc.php",
        ".php",
        "/.env",
        "/.git",
        "/.aws",
        "/.ssh",
        "/cgi-bin/",
        "wlwmanifest.xml",
        "phpmyadmin",
        "/boaform",
        "/hnap1",
        "/swagger",
        "/v3/api-docs",
        "/actuator",
        "/doc.html",
    ]
    .iter()
    .any(|k| lower.contains(k))
}

fn is_starcoin_api_host(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    h == "api.stcscan.io"
        || h == "doapi.stcscan.io"
        || h.starts_with("swap-api.")
        || h.starts_with("info-api.")
        || h.starts_with("poll-api.")
        || h.starts_with("bridge-node")
        || h.starts_with("bridge-indexer-monitor.")
        || h.starts_with("main-pool.")
}

fn is_targeted_ua(ua: &str) -> bool {
    let lower = ua.to_ascii_lowercase();
    lower.contains("curl/8.24.0-rc2")
        || lower.contains("security-research")
        || lower.contains("vuln-triage")
}

/// Judges the last WINDOW_SECS of logs of a pod that has been up for `age` seconds.
pub fn log_finding(logs: &str, age: u64) -> Finding {
    let mut alive = 0usize;
    let mut failed = 0usize;
    let mut sync_err = 0usize;
    for line in logs.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        match v["event"].as_str() {
            Some("alive") => alive += 1,
            Some("cycle_failed") | Some("refused") => failed += 1,
            Some("rpc_ban_sync_error") => sync_err += 1,
            _ => {}
        }
    }
    let problem = if age > WINDOW_SECS && alive == 0 {
        Some(format!(
            "no heartbeat in {} min (loop stalled?)",
            WINDOW_SECS / 60
        ))
    } else if failed >= 2 {
        Some(format!(
            "{failed} failed or refused cycles in {} min",
            WINDOW_SECS / 60
        ))
    } else if sync_err >= 2 {
        Some(format!(
            "{sync_err} rpc_ban_sync_error events in {} min",
            WINDOW_SECS / 60
        ))
    } else {
        None
    };
    Finding::new(
        KEY,
        problem,
        format!("alive={alive} failed={failed} rpc_sync_err={sync_err}"),
    )
}

/// Detects Starcoin-targeted bans, exploit payload probes, multi-path enumeration,
/// or auth brute-forcing within TARGETED_WINDOW_SECS of `now`.
pub fn targeted_finding(logs: &str, now: UnixSecs) -> Finding {
    let cutoff = now.saturating_sub(TARGETED_WINDOW_SECS);
    // Deduplicate by IP: ip -> short summary
    let mut offenders: BTreeMap<String, String> = BTreeMap::new();

    for line in logs.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let ev = v["event"].as_str().unwrap_or("");
        let probe = v["probe"].as_u64().unwrap_or(0);
        let distinct_denied = v["distinct_denied"].as_u64().unwrap_or(0);
        let upstream_errors = v["upstream_errors"].as_u64().unwrap_or(0);
        let auth_failures = v["auth_failures"].as_u64().unwrap_or(0);
        let relevant_ev = ev == "ban"
            || (ev == "would_ban" && (auth_failures >= 3 || distinct_denied >= 4));
        if !relevant_ev {
            continue;
        }
        let ts = v["time"].as_u64().unwrap_or(0);
        if ts < cutoff {
            continue;
        }
        let Some(ip) = v["ip"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        let ua = v["ua"].as_str().unwrap_or("");
        let top = v["top"].as_array();

        let mut targeted_sample: Option<String> = None;
        let mut any_sample: Option<String> = None;
        if let Some(items) = top {
            for item in items {
                let Some(arr) = item.as_array() else {
                    continue;
                };
                if arr.len() < 5 {
                    continue;
                }
                let host = arr[1].as_str().unwrap_or("");
                let method = arr[2].as_str().unwrap_or("");
                let uri = arr[3].as_str().unwrap_or("");
                let status = arr[4].as_u64().unwrap_or(0);
                let uri_short = sanitize_inline(uri, 64);
                let formatted = format!("{host} {method} {uri_short} -> {status}");
                if any_sample.is_none() {
                    any_sample = Some(formatted.clone());
                }
                if is_starcoin_api_host(host) && !is_generic_noise_uri(uri) {
                    targeted_sample = Some(formatted);
                    break;
                }
            }
        }

        let is_targeted = if ev == "ban" {
            auth_failures > 0
                || is_targeted_ua(ua)
                || targeted_sample.is_some()
                || (probe > 0
                    && !any_sample
                        .as_deref()
                        .map(|s| s.split_whitespace().nth(2).is_some_and(is_generic_noise_uri))
                        .unwrap_or(false))
        } else {
            // Early would_ban alerts only on poll-api auth brute force or Starcoin API enumeration.
            auth_failures >= 3 || (distinct_denied >= 4 && targeted_sample.is_some())
        };
        if !is_targeted {
            continue;
        }

        let ua_short = sanitize_inline(ua, 40);
        let mut tags = Vec::new();
        if probe > 0 {
            tags.push(format!("probe={probe}"));
        }
        if distinct_denied >= 4 {
            tags.push(format!("enum={distinct_denied}"));
        }
        if auth_failures > 0 {
            tags.push(format!("auth={auth_failures}"));
        }
        if upstream_errors >= 10 {
            tags.push(format!("fuzz={upstream_errors}"));
        }
        let tag_str = if tags.is_empty() {
            String::new()
        } else {
            format!(", {}", tags.join(" "))
        };
        let sample = targeted_sample.or(any_sample).unwrap_or_else(|| {
            if auth_failures > 0 {
                format!("auth_failures={auth_failures}")
            } else {
                format!("ua={ua_short}")
            }
        });
        let summary = format!("{ip} ({ev}{tag_str}, ua={ua_short}, {sample})");
        offenders.insert(ip.to_owned(), summary);
    }

    if offenders.is_empty() {
        return Finding::new(TARGETED_KEY, None, "no targeted bans in last 10 min");
    }

    let total = offenders.len();
    let samples: Vec<String> = offenders.values().take(MAX_SAMPLES).cloned().collect();
    let more = if total > MAX_SAMPLES {
        format!(" (+{} more)", total - MAX_SAMPLES)
    } else {
        String::new()
    };
    Finding::new(
        TARGETED_KEY,
        Some(format!(
            "{total} targeted scanner IP(s) detected in last 10 min"
        )),
        format!("{}{}", samples.join("\n"), more),
    )
}

pub async fn check(kube: &Option<Kube>, now: UnixSecs) -> EdgeBanFindings {
    let Some(k) = kube else {
        return EdgeBanFindings {
            health: Finding::new(KEY, Some("not running in Kubernetes".into()), ""),
            targeted: None,
        };
    };
    let pods: PodList = match k.get(&format!("/api/v1/namespaces/{NAMESPACE}/pods")).await {
        Ok(p) => p,
        Err(e) => {
            return EdgeBanFindings {
                health: Finding::new(KEY, Some(format!("cannot list pods: {e}")), ""),
                targeted: None,
            }
        }
    };
    let Some(pod) = live_pod(&pods) else {
        return EdgeBanFindings {
            health: Finding::new(KEY, Some("no running pod".into()), ""),
            targeted: None,
        };
    };
    let age = pod
        .status
        .start_time
        .map(|t| now.saturating_sub(t.timestamp().max(0) as u64))
        // Unknown start: judge it like an old pod rather than skip the stall check.
        .unwrap_or(u64::MAX);
    let path = format!(
        "/api/v1/namespaces/{NAMESPACE}/pods/{}/log?sinceSeconds={WINDOW_SECS}&tailLines={TAIL_LINES}",
        pod.metadata.name
    );
    match k.get_bounded_logs(&path, 8192, 4 * 1024 * 1024).await {
        Ok(logs) => EdgeBanFindings {
            health: log_finding(&logs, age),
            targeted: Some(targeted_finding(&logs, now)),
        },
        Err(e) => EdgeBanFindings {
            health: Finding::new(KEY, Some(format!("cannot read logs: {e}")), ""),
            targeted: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALIVE: &str = r#"{"time": 1, "event": "alive", "cycles": 11}"#;
    const FAILED: &str = r#"{"time": 1, "event": "cycle_failed", "error": "x", "in_a_row": 1}"#;
    const SYNC_ERR: &str = r#"{"time": 1, "event": "rpc_ban_sync_error", "error": "timeout"}"#;

    #[test]
    fn picks_the_running_pod_that_is_not_being_deleted() {
        let list: PodList = serde_json::from_value(serde_json::json!({"items": [
            {"metadata": {"name": "old", "namespace": "web-entry", "labels": {"app": "edge-ban"},
                          "deletionTimestamp": "2026-12-01T00:00:00Z"},
             "status": {"phase": "Running"}},
            {"metadata": {"name": "other", "namespace": "web-entry", "labels": {"app": "web-entry"}},
             "status": {"phase": "Running"}},
            {"metadata": {"name": "new", "namespace": "web-entry", "labels": {"app": "edge-ban"}},
             "status": {"phase": "Running", "startTime": "2026-12-01T00:01:00Z"}}
        ]}))
        .unwrap();
        let p = live_pod(&list).unwrap();
        assert_eq!(p.metadata.name, "new");
        assert!(p.status.start_time.is_some());
    }

    #[test]
    fn heartbeat_keeps_it_healthy() {
        assert_eq!(log_finding(ALIVE, 5000).problem, None);
    }

    #[test]
    fn silence_after_the_window_is_a_stall() {
        assert!(log_finding("", 5000)
            .problem
            .unwrap()
            .contains("no heartbeat"));
        assert_eq!(log_finding("", 300).problem, None);
    }

    #[test]
    fn repeated_failures_and_rpc_sync_errors_alert() {
        assert_eq!(
            log_finding(&format!("{ALIVE}\n{FAILED}"), 5000).problem,
            None
        );
        let logs = format!("{ALIVE}\n{FAILED}\n{FAILED}");
        assert!(log_finding(&logs, 5000)
            .problem
            .unwrap()
            .contains("2 failed"));
        let sync_logs = format!("{ALIVE}\n{SYNC_ERR}\n{SYNC_ERR}");
        assert!(log_finding(&sync_logs, 5000)
            .problem
            .unwrap()
            .contains("2 rpc_ban_sync_error"));
    }

    #[test]
    fn generic_wp_noise_is_ignored_while_targeted_bans_alert() {
        let wp_ban = r#"{"time": 1000, "event": "ban", "ip": "1.2.3.4", "ua": "Mozilla", "top": [[5, "stcscan.io", "GET", "/wp-includes/wlwmanifest.xml", 403]]}"#;
        assert_eq!(targeted_finding(wp_ban, 1100).problem, None);

        // Query string containing ".php" must NOT mask a targeted API path.
        let api_ban = r#"{"time": 1000, "event": "ban", "ip": "5.6.7.8", "ua": "Mozilla", "top": [[3, "api.stcscan.io", "GET", "/v2/user/code/?x=.php", 403]]}"#;
        let f = targeted_finding(&format!("{wp_ban}\n{api_ban}"), 1100);
        assert!(f.problem.unwrap().contains("1 targeted scanner"));
        assert!(f.detail.contains("5.6.7.8"));
        assert!(!f.detail.contains("1.2.3.4"));

        // vuln-triage UA on stcscan.io is also caught.
        let vt_ban = r#"{"time": 1000, "event": "ban", "ip": "7.7.7.7", "ua": "vuln-triage/1.0", "top": [[3, "stcscan.io", "GET", "/.env", 403]]}"#;
        assert!(targeted_finding(vt_ban, 1100).problem.is_some());

        // Older than TARGETED_WINDOW_SECS recovers cleanly.
        assert_eq!(targeted_finding(api_ban, 1700).problem, None);
    }

    #[test]
    fn poll_api_auth_brute_force_would_ban_alerts() {
        let auth_wb = r#"{"time": 1000, "event": "would_ban", "ip": "9.9.9.9", "ua": "curl/8.24.0-rc2", "auth_failures": 4, "top": [[4, "poll-api.starcoin.org", "POST", "/v1/polls/add", 401]]}"#;
        let f = targeted_finding(auth_wb, 1050);
        assert!(f.problem.unwrap().contains("1 targeted scanner"));
        assert!(f.detail.contains("9.9.9.9"));
        assert!(f.detail.contains("auth=4"));
    }

    #[test]
    fn probe_payload_alerts_immediately_even_on_non_api_host() {
        let probe_ban = r#"{"time": 1000, "event": "ban", "ip": "4.5.6.7", "probe": 1, "distinct_denied": 1, "ua": "AI-Agent/1.0", "top": [[1, "stcscan.io", "GET", "/main/blocks?q=../../etc/passwd", 403]]}"#;
        let f = targeted_finding(probe_ban, 1050);
        assert!(f.problem.unwrap().contains("1 targeted scanner"));
        assert!(f.detail.contains("4.5.6.7"));
        assert!(f.detail.contains("probe=1"));

        // Generic mass-scanner /cgi-bin/ traversal noise on stcscan.io should not crowd out targeted API alerts.
        let generic_cgi = r#"{"time": 1000, "event": "ban", "ip": "4.5.6.8", "probe": 1, "distinct_denied": 1, "ua": "bot", "top": [[1, "stcscan.io", "GET", "/cgi-bin/../../etc/passwd", 403]]}"#;
        assert_eq!(targeted_finding(generic_cgi, 1050).problem, None);
    }

    #[test]
    fn multi_path_api_enumeration_ban_and_would_ban_alert_while_generic_swagger_is_ignored() {
        let swagger_noise = r#"{"time": 1000, "event": "ban", "ip": "1.1.1.1", "probe": 0, "distinct_denied": 1, "ua": "Mozilla/5.0", "top": [[1, "api.stcscan.io", "GET", "/swagger-ui", 403]]}"#;
        assert_eq!(targeted_finding(swagger_noise, 1050).problem, None);

        let actuator_noise = r#"{"time": 1000, "event": "ban", "ip": "1.1.1.2", "probe": 0, "distinct_denied": 1, "ua": "Mozilla/5.0", "top": [[1, "swap-api.starcoin.org", "GET", "/actuator/env", 403]]}"#;
        assert_eq!(targeted_finding(actuator_noise, 1050).problem, None);

        let api_enum_wb = r#"{"time": 1000, "event": "would_ban", "ip": "2.2.2.2", "probe": 0, "distinct_denied": 4, "ua": "python-requests/2.31", "top": [[1, "swap-api.starcoin.org", "GET", "/main/v1/export", 403]]}"#;
        let f_wb = targeted_finding(api_enum_wb, 1050);
        assert!(f_wb.problem.unwrap().contains("1 targeted scanner"));
        assert!(f_wb.detail.contains("enum=4"));

        let api_enum_ban = r#"{"time": 1000, "event": "ban", "ip": "3.3.3.3", "probe": 0, "distinct_denied": 8, "ua": "ffuf/2.1", "top": [[1, "api.stcscan.io", "GET", "/v2/admin/users", 403]]}"#;
        let f_ban = targeted_finding(api_enum_ban, 1050);
        assert!(f_ban.problem.unwrap().contains("1 targeted scanner"));
        assert!(f_ban.detail.contains("enum=8"));

        // Non-API host would_ban enumeration noise should not page.
        let generic_wb = r#"{"time": 1000, "event": "would_ban", "ip": "4.4.4.4", "probe": 0, "distinct_denied": 5, "ua": "bot", "top": [[1, "stcscan.io", "GET", "/foo", 403]]}"#;
        assert_eq!(targeted_finding(generic_wb, 1050).problem, None);
    }
}
