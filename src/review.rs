//! Goal review evidence, freshness and independent approval.
use crate::store::Store;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Verdict {
    Approve,
    Revise,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Finding {
    severity: Severity,
    #[serde(default)]
    r#where: String,
    issue: String,
    #[serde(default)]
    evidence: String,
}
#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Severity {
    Blocking,
    Advisory,
}

pub(crate) fn record_verdict(
    store: &Store,
    goal_id: &str,
    review: &str,
    reviewer: &str,
    agent: Option<&str>,
    verdict: Verdict,
    findings: Vec<Finding>,
) -> Result<(usize, bool)> {
    crate::model::validate_id(goal_id)?;
    let _submission = store.wait_lock(&format!("{goal_id}-review-submit.lock"))?;
    let events = store.events(goal_id)?;
    let request = events
        .iter()
        .rev()
        .find(|e| e.kind == "review_requested" && e.detail["review"] == review)
        .with_context(|| format!("no review {review} was requested on {goal_id}"))?;
    ensure!(
        request.detail["reviewer"] == reviewer,
        "review {review} was requested from {}",
        request.detail["reviewer"]
    );
    ensure!(
        !events
            .iter()
            .any(|e| e.kind == "reviewed" && e.detail["review"] == review),
        "review {review} was already submitted"
    );
    ensure!(
        findings.iter().all(|f| !f.issue.trim().is_empty()),
        "every finding needs an issue"
    );
    let blocking = findings
        .iter()
        .filter(|f| f.severity == Severity::Blocking)
        .count();
    ensure!(
        (verdict == Verdict::Revise) == (blocking > 0),
        "revise needs at least one blocking finding, and approve allows none"
    );
    let goal = store.load(goal_id)?;
    let fingerprint = crate::fingerprint::digest(goal.work_dir()?)?;
    let current = fingerprint == request.detail["digest"]
        && same_contract(
            request,
            &events,
            Some(&crate::fingerprint::review_contract(&goal)?),
        );
    store.record(
        goal_id,
        "reviewed",
        json!({"review": review, "reviewer": reviewer, "agent": agent,
               "verdict": verdict, "findings": findings, "current": current,
               "fingerprint": fingerprint}),
    )?;
    Ok((blocking, current))
}

fn same_contract(
    request: &crate::events::Event,
    events: &[crate::events::Event],
    current: Option<&str>,
) -> bool {
    if let Some(expected) = request.detail["contract"].as_str() {
        return current == Some(expected);
    }
    // Older requests carry only the work fingerprint.
    !events
        .iter()
        .any(|e| e.kind == "contract_replaced" && e.at > request.at)
}

pub(crate) fn review_states(
    goal: &crate::model::Goal,
    events: &[crate::events::Event],
    fingerprints: &mut crate::fingerprint::Fingerprints,
) -> Vec<Value> {
    let mut current: Option<Option<String>> = None;
    let contract = std::cell::OnceCell::new();
    let mut states = vec![];
    for event in events.iter().filter(|e| e.kind == "reviewed") {
        let d = &event.detail;
        let request = events
            .iter()
            .find(|e| e.kind == "review_requested" && e.detail["review"] == d["review"]);
        let given = d["fingerprint"]
            .as_str()
            .or_else(|| request.and_then(|r| r.detail["digest"].as_str()));
        let contract_changed = request.is_some_and(|r| {
            !same_contract(
                r,
                events,
                contract
                    .get_or_init(|| crate::fingerprint::review_contract(goal).ok())
                    .as_deref(),
            )
        });
        let now = current
            .get_or_insert_with(|| goal.work_dir().ok().and_then(|dir| fingerprints.of(dir)));
        let fresh = match (now.as_deref(), given) {
            _ if d["current"] == false || contract_changed => "stale",
            (Some(now), Some(given)) if now == given => "current",
            (Some(_), _) => "stale",
            (None, _) => "unknown",
        };
        let findings = d["findings"].as_array().map_or(&[][..], Vec::as_slice);
        let blocking = findings
            .iter()
            .filter(|f| f["severity"] == "blocking")
            .count();
        states.push(json!({
            "review": d["review"], "reviewer": d["reviewer"], "agent": d["agent"],
            "verdict": d["verdict"], "at": event.at, "blocking": blocking,
            "advisory": findings.len() - blocking, "current_at_submit": d["current"],
            "fresh": fresh,
        }));
    }
    states
}

pub(crate) fn worker_providers(
    events: &[crate::events::Event],
) -> std::collections::BTreeSet<&str> {
    events
        .iter()
        .filter(|e| matches!(e.kind.as_str(), "assigned" | "correction"))
        .filter_map(|e| e.detail["agent"].as_str())
        .collect()
}

pub(crate) fn review_hold(
    goal: &crate::model::Goal,
    events: &[crate::events::Event],
) -> Option<String> {
    if !goal.spec.loop_policy.require_review {
        return None;
    }
    let id = &goal.id;
    let workers = worker_providers(events);
    let states = review_states(goal, events, &mut Default::default());
    let mut latest: BTreeMap<&str, &Value> = BTreeMap::new();
    for state in &states {
        if let Some(reviewer) = state["reviewer"].as_str() {
            latest.insert(reviewer, state);
        }
    }
    let text = |state: &Value, key: &str| state[key].as_str().unwrap_or_default().to_string();
    if let Some(revise) = latest
        .values()
        .find(|s| s["fresh"] == "current" && s["verdict"] == "revise")
    {
        return Some(format!(
            "loop.require_review: review {} from {} asks for a revision with {} blocking finding(s); fix them, ask again with hgm review {id} TEXT, then run hgm resume {id}",
            text(revise, "review"),
            text(revise, "reviewer"),
            revise["blocking"]
        ));
    }
    let other_provider = |s: &Value| s["agent"].as_str().is_some_and(|a| !workers.contains(a));
    if latest
        .values()
        .any(|s| s["fresh"] == "current" && s["verdict"] == "approve" && other_provider(s))
    {
        return None;
    }
    let reason = match states.iter().rev().find(|s| s["verdict"] == "approve") {
        None => "no reviewer has approved this goal".to_string(),
        Some(s) if s["fresh"] != "current" => format!(
            "approving review {} is stale: the work or contract changed after it",
            text(s, "review")
        ),
        Some(s) => format!(
            "approving review {} came from {}, a provider that worked on this goal",
            text(s, "review"),
            s["agent"].as_str().unwrap_or("an unknown provider")
        ),
    };
    let workers = if workers.is_empty() {
        "the worker's".to_string()
    } else {
        workers.into_iter().collect::<Vec<_>>().join(", ")
    };
    Some(format!(
        "loop.require_review: {reason}. Request a provider other than {workers} with hgm review {id} TEXT. After approval run hgm resume {id}"
    ))
}

#[cfg(test)]
mod tests {
    use crate::events::Event;
    use serde_json::json;

    #[test]
    fn a_verdict_goes_stale_when_the_work_dir_changes_and_require_review_needs_another_provider()
    -> anyhow::Result<()> {
        let workspace = tempfile::tempdir()?;
        let state = tempfile::tempdir()?;
        let store = crate::store::Store::new(workspace.path(), state.path())?;
        std::fs::write(workspace.path().join("a.rs"), "one")?;
        let goal = store.add(
            serde_norway::from_str(
                "objective: o\nacceptance: [a]\nloop: {require_review: true}\n",
            )?,
            None,
        )?;
        let fingerprint = crate::fingerprint::digest(workspace.path())?;
        let event = |kind: &str, detail: serde_json::Value| Event::new(&goal.id, kind, detail);
        let verdict = |review: &str, reviewer: &str, agent: &str, verdict: &str| {
            let blocking = if verdict == "revise" {
                json!([{"severity": "blocking", "issue": "fails"}])
            } else {
                json!([])
            };
            event(
                "reviewed",
                json!({"review": review, "reviewer": reviewer, "agent": agent,
                       "verdict": verdict, "findings": blocking, "current": true,
                       "fingerprint": fingerprint}),
            )
        };
        let hold = |events: &[Event]| super::review_hold(&goal, events);
        let mut events = vec![event(
            "assigned",
            json!({"task": "work", "agent": "claude"}),
        )];
        assert!(
            hold(&events)
                .unwrap()
                .contains("no reviewer has approved this goal")
        );
        events.push(verdict("r-1", "reviewer", "claude", "approve"));
        let same = hold(&events).unwrap();
        assert!(
            same.contains("came from claude, a provider that worked on this goal")
                && same.contains("other than claude")
                && same.contains(&format!("hgm resume {}", goal.id)),
            "{same}"
        );
        events.push(verdict("r-2", "second", "codex", "approve"));
        assert_eq!(hold(&events), None);
        events.push(verdict("r-3", "reviewer", "claude", "revise"));
        assert!(
            hold(&events)
                .unwrap()
                .contains("review r-3 from reviewer asks for a revision with 1 blocking")
        );
        events.pop();

        let states = super::review_states(&goal, &events, &mut Default::default());
        assert!(states.iter().all(|s| s["fresh"] == "current"), "{states:?}");
        std::fs::write(workspace.path().join("a.rs"), "changed")?;
        let states = super::review_states(&goal, &events, &mut Default::default());
        assert!(states.iter().all(|s| s["fresh"] == "stale"), "{states:?}");
        assert!(
            hold(&events)
                .unwrap()
                .contains("approving review r-2 is stale")
        );

        let plain = store.add(
            serde_norway::from_str("objective: o\nacceptance: [a]\n")?,
            None,
        )?;
        assert_eq!(super::review_hold(&plain, &[]), None);
        Ok(())
    }
}
