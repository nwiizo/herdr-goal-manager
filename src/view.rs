use crate::{
    model::{Attempt, Control, Goal},
    store::Store,
};
use anyhow::Result;
pub(crate) fn print_list(goals: &[Goal]) {
    if goals.is_empty() {
        println!("No goals. Use 'new' in the panel or 'hgm init' for a goal file.");
    }
    for (i, goal) in goals.iter().enumerate() {
        println!(
            "{}  {:?}  {}/{} tasks  {} [{}]",
            i + 1,
            goal.status,
            goal.tasks.iter().filter(|t| t.succeeded()).count(),
            goal.tasks.len(),
            goal.spec.objective,
            goal.id
        );
    }
}
pub(crate) fn print_goal(goal: &Goal, store: &Store, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(goal)?);
        return Ok(());
    }
    println!(
        "{}  {:?}\n{}\nWorkspace: {}",
        goal.id,
        goal.status,
        goal.spec.objective,
        goal.workspace.display()
    );
    for (i, criterion) in goal.spec.acceptance.iter().enumerate() {
        println!("  AC{}: {criterion}", i + 1);
    }
    for task in &goal.tasks {
        let state = if task.manual_evidence.is_some() {
            "manual completion".into()
        } else {
            task.attempts.last().map_or(
                if task.spec.runner.is_none() {
                    "human task".into()
                } else {
                    "pending".into()
                },
                |a| format!("{:?}", a.status),
            )
        };
        println!(
            "  {}: {} — {} (depends on: {})",
            task.spec.id,
            state,
            task.spec.instruction,
            task.spec.depends_on.join(", ")
        );
        if let Some(evidence) = &task.manual_evidence {
            println!("    Evidence: {}", evidence.note);
        }
        print_attempts(&task.attempts);
    }
    if !goal.plans.is_empty() {
        println!("Planning:");
        print_attempts(&goal.plans);
    }
    if !goal.repairs.is_empty() {
        println!("Repairs:");
        print_attempts(&goal.repairs);
    }
    for (i, verification) in goal.verifications.iter().enumerate() {
        println!(
            "Verification {}: {} checks, finished={}",
            i + 1,
            verification.results.len(),
            verification.finished_at.is_some()
        );
        for check in &verification.results {
            println!(
                "  {}: {:?} [{}]\n    {}",
                check.name, check.attempt.status, check.attempt.id, check.detail
            );
        }
    }
    for guidance in &goal.guidance {
        println!("Guidance (next attempt): {}", guidance.note);
    }
    if let Some(evidence) = &goal.acceptance {
        println!("Accepted: {}", evidence.note);
    }
    if goal.control != Control::Run {
        println!("Requested: {:?}", goal.control);
    }
    if let Some(message) = &goal.message {
        println!("{message}");
    }
    println!("Logs: {}", store.runs_directory().display());
    Ok(())
}
fn print_attempts(attempts: &[Attempt]) {
    for attempt in attempts {
        println!(
            "    {}: {:?}{}",
            attempt.id,
            attempt.status,
            attempt
                .error
                .as_ref()
                .map(|e| format!(" — {e}"))
                .unwrap_or_default()
        );
    }
}

pub(crate) fn status_rows(goals: &[Goal]) -> Vec<serde_json::Value> {
    use crate::model::GoalStatus;
    goals
        .iter()
        .map(|goal| {
            let finished = matches!(goal.status, GoalStatus::Completed | GoalStatus::Cancelled);
            let waiting = goal.waiting.as_ref().filter(|_| !finished);
            let next = match goal.status {
                GoalStatus::Completed | GoalStatus::Cancelled => "none",
                GoalStatus::Running => "inspect_execution",
                GoalStatus::ReadyForReview => "review_and_accept",
                GoalStatus::Paused if goal.waiting.is_some() => "answer_wait",
                GoalStatus::Paused => "resolve_wait_then_resume",
                _ if goal.tasks.iter().enumerate().any(|(i, t)| {
                    t.spec.runner.is_none() && !t.succeeded() && goal.dependencies_done(i)
                }) =>
                {
                    "complete_human_work"
                }
                GoalStatus::Ready => "start_work",
                _ => "inspect_and_resume",
            };
            serde_json::json!({"id":goal.id,"objective":goal.spec.objective,"status":goal.status,
            "completed_tasks":goal.tasks.iter().filter(|t|t.succeeded()).count(),
            "total_tasks":goal.tasks.len(),"next_action":next,"message":goal.message,
            "waiting_for":waiting.map(|w| &w.note)})
        })
        .collect()
}
fn print_rows(
    rows: &[serde_json::Value],
    json_output: bool,
    empty: &str,
    entry: impl Fn(&serde_json::Value) -> String,
) -> Result<()> {
    if json_output {
        println!("{}", serde_json::to_string_pretty(rows)?);
    } else if rows.is_empty() {
        println!("{empty}");
    } else {
        for row in rows {
            println!("{}", entry(row));
        }
    }
    Ok(())
}
fn text(row: &serde_json::Value, key: &str) -> String {
    row[key].as_str().unwrap_or_default().to_string()
}
pub(crate) fn print_status_rows(rows: &[serde_json::Value], json_output: bool) -> Result<()> {
    print_rows(
        rows,
        json_output,
        "No tracked goals. Start hgm and talk about what you want to move forward.",
        |row| {
            let waiting = row["waiting_for"]
                .as_str()
                .map(|reason| format!("\n  Waiting for you: {reason}"))
                .unwrap_or_default();
            let run = row
                .get("run_class")
                .map(|class| format!(" · run: {}", class.as_str().unwrap_or("pending")))
                .unwrap_or_default();
            let idle = row
                .get("idle")
                .map(|idle| {
                    format!(
                        "\n  {} idle {} short of completion",
                        idle["role"].as_str().unwrap_or("main"),
                        crate::watch_view::duration(idle["secs"].as_i64().unwrap_or(0))
                    )
                })
                .unwrap_or_default();
            let mut core = String::new();
            if let Some(decision) = row["decision"].as_str() {
                core.push_str(&format!("\n  Decision: {decision}"));
            }
            if let Some(jobs) = row["core_jobs"].as_array() {
                for j in jobs
                    .iter()
                    .filter(|j| j["state"] == "live")
                    .chain(jobs.last().filter(|j| j["state"] != "live"))
                {
                    let state = text(j, "state");
                    let report = j["status"]
                        .as_str()
                        .map(|s| format!(" ({s})"))
                        .unwrap_or_default();
                    core.push_str(&format!(
                        "\n  {}: {state}{report} · hgm follow {} --job {}",
                        text(j, "operation"),
                        text(row, "id"),
                        text(j, "name")
                    ));
                }
            }
            let native = row
                .get("native_goal")
                .map(|native| format!("\n  native goal: {}", crate::cli::native_text(native)))
                .unwrap_or_default();
            let manager = row
                .get("manager_goal")
                .map(|manager| format!("\n  manager goal: {}", crate::manager_goal::text(manager)))
                .unwrap_or_default();
            let review = row
                .get("review")
                .map(|review| format!("\n  review: {}", crate::packet::review_line(review)))
                .unwrap_or_default();
            format!(
                "{} — {}\n  Next: {} · {}/{} tasks · {}{run}{idle}{native}{manager}{review}{waiting}{core}",
                text(row, "objective"),
                text(row, "status"),
                text(row, "next_action"),
                row["completed_tasks"],
                row["total_tasks"],
                text(row, "id"),
            )
        },
    )
}

pub(crate) fn terminal_text(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

pub(crate) fn inbox_rows(store: &Store, goals: &[Goal]) -> Result<Vec<serde_json::Value>> {
    use crate::model::GoalStatus;
    let mut rows = vec![];
    let holds = crate::watch::held_goals(store)?;
    for goal in goals {
        if matches!(goal.status, GoalStatus::Completed | GoalStatus::Cancelled) {
            continue;
        }
        let events = store.events(&goal.id)?;
        let blocking = events
            .last()
            .filter(|event| {
                (event.kind == "attention" && event.detail["cause"] != crate::watch::IDLE_NOTICE)
                    || (event.kind == "watch_ended" && event.detail["notify"] == true)
            })
            .or_else(|| {
                let cause = holds.get(&goal.id)?;
                events
                    .iter()
                    .rev()
                    .find(|e| e.kind == "attention" && e.detail["cause"].as_str() == Some(cause))
            });
        let message = || goal.message.clone().unwrap_or_default();
        let waiting = goal.waiting.as_ref().map(|w| w.note.clone());
        let (kind, reason, since) = if let Some(event) = &blocking {
            let kind = if event.kind == "attention" {
                "agent_needs_you"
            } else {
                "monitoring_stopped"
            };
            (
                kind,
                event.detail["reason"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                event.at,
            )
        } else if goal.status == GoalStatus::ReadyForReview {
            (
                "review_result",
                waiting.unwrap_or_else(message),
                goal.updated_at,
            )
        } else if let Some(reason) = waiting {
            ("answer_manager", reason, goal.updated_at)
        } else if goal.status == GoalStatus::NeedsInput {
            ("provide_input", message(), goal.updated_at)
        } else {
            continue;
        };
        rows.push(serde_json::json!({
            "id": goal.id, "objective": goal.spec.objective,
            "kind": kind, "reason": reason, "since": since,
        }));
    }
    Ok(rows)
}
pub(crate) fn print_inbox_rows(rows: &[serde_json::Value], json_output: bool) -> Result<()> {
    print_rows(rows, json_output, "Nothing needs you right now.", |row| {
        format!(
            "[{}] {} — {}\n  {}",
            text(row, "kind"),
            text(row, "objective"),
            text(row, "reason"),
            text(row, "id"),
        )
    })
}

pub(crate) fn print_short(goal: &Goal) {
    let status = serde_json::to_value(goal.status)
        .ok()
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default();
    println!("{}  {status}\n  Next: {}", goal.id, next_step(goal));
    if let Some(message) = goal.message.as_deref().filter(|m| !m.is_empty()) {
        println!("  {message}");
    }
}
fn next_step(goal: &Goal) -> String {
    use crate::model::GoalStatus;
    let id = &goal.id;
    let open_task = goal
        .tasks
        .iter()
        .enumerate()
        .find(|(i, t)| t.spec.runner.is_none() && !t.succeeded() && goal.dependencies_done(*i))
        .map(|(_, t)| t.spec.id.clone());
    match goal.status {
        GoalStatus::Completed | GoalStatus::Cancelled => "nothing; the goal is finished".into(),
        GoalStatus::ReadyForReview => format!(
            "review with hgm packet {id}, then hgm accept {id} --evidence TEXT or hgm revise {id} --feedback TEXT"
        ),
        GoalStatus::Paused if goal.waiting.is_some() => {
            format!("answer what it waits for (hgm show {id}), then hgm resume {id}")
        }
        GoalStatus::Paused => format!("hgm resume {id}"),
        GoalStatus::Running => format!("inspect the run with hgm show {id}"),
        _ if goal.confirmed.is_none() => {
            format!("record the user's agreement with hgm confirm {id} --evidence TEXT")
        }
        _ => match open_task {
            Some(task) => format!(
                "finish task {task}, then record the result with hgm complete {id} {task} --evidence TEXT"
            ),
            None if goal.status == GoalStatus::Ready => format!("hgm run {id}"),
            None => format!("hgm resume {id}"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Evidence, GoalStatus};

    #[test]
    fn finished_goals_need_nobody_whatever_they_kept() -> Result<()> {
        let workspace = tempfile::tempdir()?;
        let state = tempfile::tempdir()?;
        let store = Store::new(workspace.path(), state.path())?;
        let spec = || serde_norway::from_str("objective: Review\nacceptance: [Reviewed]\n");
        let mut ids = vec![];
        for status in [
            GoalStatus::Completed,
            GoalStatus::Cancelled,
            GoalStatus::Paused,
        ] {
            let id = store.add(spec()?, None)?.id;
            store.update(&id, |goal| {
                goal.status = status;
                goal.waiting = Some(Evidence {
                    note: "Ask the user".into(),
                    recorded_at: chrono::Utc::now(),
                });
                Ok(())
            })?;
            store.record(&id, "attention", serde_json::json!({"reason": "dialog"}))?;
            ids.push(id);
        }
        let rows = inbox_rows(&store, &store.list()?)?;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["id"], ids[2]);
        let waits: Vec<_> = status_rows(&store.list()?)
            .iter()
            .map(|row| row["waiting_for"].clone())
            .collect();
        assert_eq!(
            waits,
            [
                serde_json::Value::Null,
                serde_json::Value::Null,
                "Ask the user".into()
            ]
        );
        Ok(())
    }
}
