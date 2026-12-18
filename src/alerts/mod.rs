// Copyright (c) The Starcoin Core Contributors
// SPDX-License-Identifier: Apache-2.0

//! Infrastructure alerts: Main block production, pool settlement and payouts, bridge transfers,
//! bridge pause and indexer lag, public site and API availability, miners online, the edge-ban
//! loop, disk usage, pod crashes, Main seed lag, and chain-wide supply, Treasury, DAO and config
//! changes. Each check runs on its own schedule in one thread and reports through the same
//! Telegram bot as the large-transfer alerts.

pub mod bridge;
pub mod chain;
pub mod disk;
pub mod edge_ban;
pub mod endpoints;
pub mod governance;
pub mod indexer;
pub mod kube;
pub mod pods;
pub mod rpc_security;
pub mod rule;

use crate::telegram::TelegramBot;
use rule::{Action, Alarm, Finding, Rule, UnixSecs};
use std::{collections::HashMap, sync::Arc, thread::JoinHandle, time::Duration};
use tracing::{error, info, warn};

const BLOCK: Rule = Rule {
    every: Duration::from_secs(60),
    after: 1,
    repeat: Duration::from_secs(1200),
};
const SETTLEMENT: Rule = Rule {
    every: Duration::from_secs(60),
    after: 3,
    repeat: Duration::from_secs(1200),
};
const DISK: Rule = Rule {
    every: Duration::from_secs(300),
    after: 1,
    repeat: Duration::from_secs(6 * 3600),
};
const POD: Rule = Rule {
    every: Duration::from_secs(60),
    after: 1,
    repeat: Duration::from_secs(1200),
};
/// Shares POD's schedule; three bad checks ride out a planned seed restart.
const SEED_LAG: Rule = Rule {
    every: Duration::from_secs(60),
    after: 3,
    repeat: Duration::from_secs(1200),
};
/// A paused bridge alerts at once.
const BRIDGE_PAUSED: Rule = Rule {
    every: Duration::from_secs(60),
    after: 1,
    repeat: Duration::from_secs(1200),
};
/// Indexer reachability and lag: three bad minutes ride out restarts and RPC blips.
const INDEXER_LAG: Rule = Rule {
    every: Duration::from_secs(60),
    after: 3,
    repeat: Duration::from_secs(1200),
};
/// Endpoints debounce per URL themselves (endpoints::FAILED_PASSES), so this alerts at once.
const ENDPOINT: Rule = Rule {
    every: Duration::from_secs(60),
    after: 1,
    repeat: Duration::from_secs(1200),
};
/// Miners online: three bad minutes ride out a pool restart.
const MINERS: Rule = Rule {
    every: Duration::from_secs(60),
    after: 3,
    repeat: Duration::from_secs(1200),
};
/// Two bad passes (10 min) ride out a rollout or a kube API blip.
const EDGE_BAN: Rule = Rule {
    every: Duration::from_secs(300),
    after: 2,
    repeat: Duration::from_secs(6 * 3600),
};
/// Active-attack alerts: fire immediately on confirmed hits, cooled down to 1 message per 30 min.
const SECURITY_ALERT: Rule = Rule {
    every: Duration::from_secs(120),
    after: 1,
    repeat: Duration::from_secs(1800),
};
const BRIDGE_EVERY: Duration = Duration::from_secs(300);
const GOVERNANCE_EVERY: Duration = Duration::from_secs(120);
const TICK: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Check {
    Block,
    Settlement,
    Disk,
    Bridge,
    Pods,
    Governance,
    Indexer,
    Endpoints,
    EdgeBan,
    Security,
}

impl Check {
    const ALL: [Check; 10] = [
        Check::Block,
        Check::Settlement,
        Check::Disk,
        Check::Bridge,
        Check::Pods,
        Check::Governance,
        Check::Indexer,
        Check::Endpoints,
        Check::EdgeBan,
        Check::Security,
    ];

    fn every(self) -> Duration {
        match self {
            Check::Block => BLOCK.every,
            Check::Settlement => SETTLEMENT.every,
            Check::Disk => DISK.every,
            Check::Bridge => BRIDGE_EVERY,
            Check::Pods => POD.every,
            Check::Governance => GOVERNANCE_EVERY,
            Check::Indexer => INDEXER_LAG.every,
            Check::Endpoints => ENDPOINT.every,
            Check::EdgeBan => EDGE_BAN.every,
            Check::Security => SECURITY_ALERT.every,
        }
    }
}

fn now() -> UnixSecs {
    chrono::Utc::now().timestamp() as UnixSecs
}

/// Applies the rule to informational security notices (e.g. already-blocked scans):
/// sends `[INFO]` instead of `[ALERT]` and suppresses `[RECOVERY]` noise.
fn info_messages(
    alarms: &mut HashMap<String, Alarm>,
    findings: Vec<Finding>,
    now: UnixSecs,
    rule: &Rule,
) -> Vec<String> {
    let mut out = vec![];
    for f in findings {
        if let Some(p) = &f.problem {
            info!("alerts | {}: {p} {}", f.key, f.detail);
        }
        let alarm = alarms.entry(f.key.clone()).or_default();
        let (next, action) = alarm.step(f.problem.is_some(), now, rule);
        *alarm = next;
        if matches!(action, Some(Action::Alert)) {
            out.push(format!(
                "[INFO] Starcoin {}: {}\n{}",
                f.key,
                f.problem.unwrap_or_default(),
                f.detail
            ));
        }
    }
    out
}

/// Applies the rule to each finding and returns the messages to send.
fn messages(
    alarms: &mut HashMap<String, Alarm>,
    findings: Vec<Finding>,
    now: UnixSecs,
    rule: &Rule,
) -> Vec<String> {
    let mut out = vec![];
    for f in findings {
        if let Some(p) = &f.problem {
            warn!("alerts | {}: {p} {}", f.key, f.detail);
        }
        let alarm = alarms.entry(f.key.clone()).or_default();
        let (next, action) = alarm.step(f.problem.is_some(), now, rule);
        *alarm = next;
        match action {
            Some(Action::Alert) => out.push(format!(
                "[ALERT] Starcoin {}: {}\n{}",
                f.key,
                f.problem.unwrap_or_default(),
                f.detail
            )),
            Some(Action::Recover) => {
                out.push(format!("[RECOVERY] Starcoin {}\n{}", f.key, f.detail))
            }
            None => {}
        }
    }
    out
}

/// Recovers bad alarms under `prefix` whose key no longer appears (a deleted pod never reports
/// healthy again, so its alarm would stay bad forever).
fn retire_missing(
    alarms: &mut HashMap<String, Alarm>,
    prefix: &str,
    present: &[Finding],
) -> Vec<String> {
    let gone: Vec<String> = alarms
        .keys()
        .filter(|k| k.starts_with(prefix) && !present.iter().any(|f| &f.key == *k))
        .cloned()
        .collect();
    let mut out = vec![];
    for k in gone {
        if alarms.remove(&k).is_some_and(|a| a.was_sent()) {
            out.push(format!(
                "[RECOVERY] Starcoin {k}
gone"
            ));
        }
    }
    out
}

/// Checks that keep state between passes.
#[derive(Default)]
struct Stateful {
    bridge: bridge::Bridge,
    governance: governance::Governance,
    endpoints: endpoints::Endpoints,
}

/// Runs one check and returns the messages to send.
async fn run_check(
    check: Check,
    alarms: &mut HashMap<String, Alarm>,
    state: &mut Stateful,
    http: &reqwest::Client,
    kube: &Option<kube::Kube>,
    t: UnixSecs,
) -> Vec<String> {
    match check {
        Check::Block => messages(alarms, chain::check_block(http, t).await, t, &BLOCK),
        Check::Settlement => messages(
            alarms,
            chain::check_settlement(http, t).await,
            t,
            &SETTLEMENT,
        ),
        Check::Disk => messages(alarms, disk::check(kube, t).await, t, &DISK),
        Check::Bridge => state.bridge.run(http, t).await,
        Check::Governance => state.governance.run(http, t).await,
        Check::Pods => {
            let (pod, lag) = pods::check(kube, http, t).await;
            let listed = pod
                .iter()
                .any(|f| f.key == "pods-read" && f.problem.is_none());
            let mut m = if listed {
                retire_missing(alarms, "pod ", &pod)
            } else {
                vec![]
            };
            m.extend(messages(alarms, pod, t, &POD));
            m.extend(messages(alarms, lag, t, &SEED_LAG));
            m
        }
        Check::Indexer => {
            let f = indexer::check(http).await;
            let mut m = messages(alarms, f.paused, t, &BRIDGE_PAUSED);
            m.extend(messages(alarms, f.slow, t, &INDEXER_LAG));
            m
        }
        Check::Endpoints => {
            let f = state.endpoints.check(http).await;
            let mut m = messages(alarms, vec![f.endpoints], t, &ENDPOINT);
            m.extend(messages(alarms, vec![f.miners], t, &MINERS));
            m
        }
        Check::EdgeBan => {
            let f = edge_ban::check(kube, t).await;
            let mut m = messages(alarms, vec![f.health], t, &EDGE_BAN);
            if let Some(targeted) = f.targeted {
                m.extend(info_messages(alarms, vec![targeted], t, &SECURITY_ALERT));
            }
            m
        }
        Check::Security => {
            let f = rpc_security::check(kube).await;
            let mut m = messages(alarms, vec![f.log_read], t, &EDGE_BAN);
            if let Some(rpc) = f.rpc {
                m.extend(messages(alarms, vec![rpc], t, &SECURITY_ALERT));
            }
            if let Some(bridge) = f.bridge_probes {
                m.extend(info_messages(alarms, vec![bridge], t, &SECURITY_ALERT));
            }
            m
        }
    }
}

pub fn run(tg_bot: Arc<TelegramBot>) -> anyhow::Result<JoinHandle<()>> {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()?;
    let kube = match kube::Kube::in_cluster() {
        Ok(k) => Some(k),
        Err(e) => {
            warn!("alerts | disk and pod checks disabled until restart: {e}");
            None
        }
    };
    Ok(std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            info!("alerts | started");
            let mut alarms = HashMap::new();
            let mut state = Stateful::default();
            let mut due: HashMap<Check, UnixSecs> = HashMap::new();
            loop {
                let t = now();
                for check in Check::ALL {
                    if due.get(&check).is_some_and(|d| *d > t) {
                        continue;
                    }
                    due.insert(check, t + check.every().as_secs());
                    let msgs = run_check(check, &mut alarms, &mut state, &http, &kube, t).await;
                    let bad: Vec<_> = alarms
                        .iter()
                        .filter(|(_, a)| a.is_bad())
                        .map(|(k, _)| k.as_str())
                        .collect();
                    info!("alerts | {check:?} done, bad={bad:?}");
                    for m in msgs {
                        if let Err(e) = tg_bot.send_message(&m).await {
                            error!("alerts | telegram failed: {e}; message: {m}");
                        }
                    }
                }
                tokio::time::sleep(TICK).await;
            }
        });
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alert_and_recovery_messages() {
        let mut alarms = HashMap::new();
        let bad = vec![Finding::new(
            "pvc a/b",
            Some("above 85%".into()),
            "90% used",
        )];
        let m = messages(&mut alarms, bad, 0, &DISK);
        assert_eq!(m, vec!["[ALERT] Starcoin pvc a/b: above 85%\n90% used"]);
        let good = vec![Finding::new("pvc a/b", None, "70% used")];
        let m = messages(&mut alarms, good, 300, &DISK);
        assert_eq!(m, vec!["[RECOVERY] Starcoin pvc a/b\n70% used"]);
    }

    #[test]
    fn a_deleted_pod_recovers_once() {
        let mut alarms = HashMap::new();
        let crash = vec![Finding::new("pod ns/old", Some("restarted".into()), "")];
        assert_eq!(messages(&mut alarms, crash, 0, &POD).len(), 1);
        let now_listed = vec![Finding::new("pod ns/new", None, "")];
        let m = retire_missing(&mut alarms, "pod ", &now_listed);
        assert_eq!(m, vec!["[RECOVERY] Starcoin pod ns/old\ngone"]);
        assert!(retire_missing(&mut alarms, "pod ", &now_listed).is_empty());
    }
}
