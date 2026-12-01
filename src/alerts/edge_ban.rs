// Copyright (c) The Starcoin Core Contributors
// SPDX-License-Identifier: Apache-2.0

//! web-entry/deploy/edge-ban (bans scanner IPs at the origin) must keep cycling. It logs
//! {"event":"alive"} every 10 cycles (~10 min) and {"event":"cycle_failed"} or
//! {"event":"refused"} when a cycle goes wrong; a stalled loop logs nothing. Crashes and
//! restarts are already covered by the pod check. Needs `get pods/log` in web-entry.

use super::kube::Kube;
use super::pods::{Pod, PodList};
use super::rule::{Finding, UnixSecs};

const NAMESPACE: &str = "web-entry";
const APP: &str = "edge-ban";
const WINDOW_SECS: u64 = 1200;
const KEY: &str = "edge-ban";

/// The edge-ban pod whose logs to read: running and not being deleted.
fn live_pod(pods: &PodList) -> Option<&Pod> {
    pods.items.iter().find(|p| {
        p.metadata.namespace == NAMESPACE
            && p.metadata.labels.get("app").map(String::as_str) == Some(APP)
            && p.metadata.deletion_timestamp.is_none()
            && p.status.phase == "Running"
    })
}

fn event(line: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    v["event"].as_str().map(str::to_owned)
}

/// Judges the last WINDOW_SECS of logs of a pod that has been up for `age` seconds.
pub fn log_finding(logs: &str, age: u64) -> Finding {
    let events: Vec<String> = logs.lines().filter_map(event).collect();
    let alive = events.iter().filter(|e| *e == "alive").count();
    let failed = events
        .iter()
        .filter(|e| *e == "cycle_failed" || *e == "refused")
        .count();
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
    } else {
        None
    };
    Finding::new(KEY, problem, format!("alive={alive} failed={failed}"))
}

pub async fn check(kube: &Option<Kube>, now: UnixSecs) -> Vec<Finding> {
    let Some(k) = kube else {
        return vec![Finding::new(
            KEY,
            Some("not running in Kubernetes".into()),
            "",
        )];
    };
    let pods: PodList = match k.get(&format!("/api/v1/namespaces/{NAMESPACE}/pods")).await {
        Ok(p) => p,
        Err(e) => {
            return vec![Finding::new(
                KEY,
                Some(format!("cannot list pods: {e}")),
                "",
            )]
        }
    };
    let Some(pod) = live_pod(&pods) else {
        return vec![Finding::new(KEY, Some("no running pod".into()), "")];
    };
    let age = pod
        .status
        .start_time
        .map(|t| now.saturating_sub(t.timestamp().max(0) as u64))
        // Unknown start: judge it like an old pod rather than skip the stall check.
        .unwrap_or(u64::MAX);
    let path = format!(
        "/api/v1/namespaces/{NAMESPACE}/pods/{}/log?sinceSeconds={WINDOW_SECS}",
        pod.metadata.name
    );
    match k.get_text(&path).await {
        Ok(logs) => vec![log_finding(&logs, age)],
        Err(e) => vec![Finding::new(
            KEY,
            Some(format!("cannot read logs: {e}")),
            "",
        )],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALIVE: &str = r#"{"time": 1, "event": "alive", "cycles": 11}"#;
    const FAILED: &str = r#"{"time": 1, "event": "cycle_failed", "error": "x", "in_a_row": 1}"#;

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
        // A pod younger than the window has not had to log a heartbeat yet.
        assert_eq!(log_finding("", 300).problem, None);
    }

    #[test]
    fn repeated_failures_are_a_problem() {
        assert_eq!(
            log_finding(&format!("{ALIVE}\n{FAILED}"), 5000).problem,
            None
        );
        let logs = format!("{ALIVE}\n{FAILED}\n{FAILED}");
        assert!(log_finding(&logs, 5000)
            .problem
            .unwrap()
            .contains("2 failed"));
    }
}
