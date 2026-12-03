//! Join Core's process observations to HGM's durable goal and review records.
use crate::{
    events::Event,
    herdr_core::Location,
    model::{AttemptStatus, Goal, GoalStatus},
    store::Store,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    sync::mpsc,
    task::{JoinHandle, JoinSet},
};

#[derive(Deserialize)]
struct Terminal {
    address: String,
    name: Option<String>,
    state: String,
    status: Option<String>,
    exit_code: Option<i64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReviewOutcome {
    Recorded,
    Failed,
}

#[derive(Serialize)]
pub(crate) struct Job {
    #[serde(flatten)]
    location: Location,
    name: String,
    requested_at: chrono::DateTime<chrono::Utc>,
    operation: String,
    terminal: Option<String>,
    state: String,
    status: Option<String>,
    exit_code: Option<i64>,
    detail: Option<String>,
    #[serde(skip)]
    review_outcome: Option<ReviewOutcome>,
}

impl Job {
    fn live(&self) -> bool {
        self.state == "live"
    }
    fn failed(&self) -> bool {
        (self.live() && self.status.as_deref() == Some("error"))
            || (self.state == "finished" && self.exit_code != Some(0))
    }
}

fn requests(events: Vec<Event>) -> Result<Vec<Job>> {
    let mut jobs: Vec<Job> = Vec::new();
    let mut indexes = BTreeMap::new();
    for e in events {
        let d = &e.detail;
        let Some(name) = d["name"].as_str().or_else(|| d["review"].as_str()) else {
            continue;
        };
        match e.kind.as_str() {
            "core_execution_requested" | "review_requested" => {
                // Earlier receipts had no session. Never resolve them in the caller's session.
                let Some(location) = d.get("core") else {
                    continue;
                };
                indexes.insert(name.to_owned(), jobs.len());
                jobs.push(Job {
                    location: serde_json::from_value(location.clone())?,
                    name: name.into(),
                    requested_at: e.at,
                    operation: d["operation"].as_str().unwrap_or("review").into(),
                    terminal: None,
                    state: "missing".into(),
                    status: None,
                    exit_code: None,
                    detail: None,
                    review_outcome: None,
                });
            }
            "core_execution_dispatched" | "review_dispatched" | "review_failed" | "reviewed" => {
                if let Some(&i) = indexes.get(name) {
                    if e.kind == "reviewed" {
                        jobs[i].review_outcome = Some(ReviewOutcome::Recorded);
                    } else if e.kind == "review_failed" {
                        jobs[i].review_outcome = Some(ReviewOutcome::Failed);
                        jobs[i].detail = d["reason"].as_str().map(String::from);
                    } else {
                        jobs[i].terminal = d["terminal"].as_str().map(String::from);
                    }
                }
            }
            _ => {}
        }
    }
    Ok(jobs)
}

type Inventory = BTreeMap<String, Terminal>;

async fn inventory(location: &Location) -> Result<Inventory> {
    let out = tokio::time::timeout(
        Duration::from_secs(4),
        location
            .command()
            .args(["ls", "--all", "--json", "--label", "hgm=job"])
            .stdin(Stdio::null())
            .output(),
    )
    .await
    .context("Core inventory timed out")??;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    #[derive(Deserialize)]
    struct List {
        terminals: Vec<Terminal>,
    }
    let list: List = serde_json::from_slice(&out.stdout)?;
    Ok(list
        .terminals
        .into_iter()
        .filter_map(|t| Some((t.name.clone()?, t)))
        .collect())
}

pub(crate) struct Snapshot {
    pub jobs: BTreeMap<String, Vec<Job>>,
    locations: BTreeSet<Location>,
}

impl Snapshot {
    pub async fn load(store: &Store, goals: &[Goal]) -> Result<Self> {
        let mut jobs = BTreeMap::new();
        let mut locations = BTreeSet::new();
        for goal in goals {
            let requested = requests(store.events(&goal.id)?)?;
            locations.extend(requested.iter().map(|job| job.location.clone()));
            jobs.insert(goal.id.clone(), requested);
        }
        let mut tasks = JoinSet::new();
        for location in locations.iter().cloned() {
            tasks.spawn(async move {
                let result = inventory(&location).await.map_err(|e| format!("{e:#}"));
                (location, result)
            });
        }
        let mut inventories = BTreeMap::new();
        while let Some(result) = tasks.join_next().await {
            let (location, inventory) = result?;
            inventories.insert(location, inventory);
        }
        for job in jobs.values_mut().flatten() {
            match &inventories[&job.location] {
                Ok(list) => {
                    if let Some(t) = list.get(&job.name)
                        && job.terminal.as_ref().is_none_or(|addr| addr == &t.address)
                    {
                        job.terminal = Some(t.address.clone());
                        job.state.clone_from(&t.state);
                        job.status.clone_from(&t.status);
                        job.exit_code = t.exit_code;
                    }
                }
                Err(error) => {
                    job.state = "unavailable".into();
                    if job.detail.is_none() {
                        job.detail = Some(error.clone());
                    }
                }
            }
        }
        Ok(Self { jobs, locations })
    }
}

pub(crate) fn decision(goal: &Goal, jobs: &[Job]) -> Option<&'static str> {
    use GoalStatus::*;
    if matches!(goal.status, Completed | Cancelled) {
        return None;
    }
    if jobs
        .iter()
        .any(|j| j.live() && j.status.as_deref() == Some("blocked"))
    {
        return Some("input_needed");
    }
    let latest_review = jobs.iter().rev().find(|j| j.operation == "review");
    if latest_review.is_some_and(|j| match j.review_outcome {
        Some(ReviewOutcome::Failed) => true,
        Some(ReviewOutcome::Recorded) => false,
        None => j.failed(),
    }) {
        return Some("review_failed");
    }
    if latest_review.is_some_and(|j| {
        j.review_outcome.is_none()
            && matches!(j.state.as_str(), "missing" | "unavailable" | "finished")
    }) {
        return Some("inspect_review");
    }
    let run = jobs.iter().rev().find(|j| j.operation != "review");
    if goal.status == NeedsInput {
        let failed = |a: &crate::model::Attempt| a.status == AttemptStatus::Failed;
        let failed_this_run = |a: &crate::model::Attempt| {
            failed(a) && run.is_none_or(|job| a.started_at >= job.requested_at)
        };
        if goal
            .tasks
            .iter()
            .any(|task| !task.succeeded() && task.attempts.last().is_some_and(failed))
            || goal.plans.last().is_some_and(failed_this_run)
            || goal.repairs.last().is_some_and(failed_this_run)
            || goal
                .verifications
                .last()
                .is_some_and(|v| v.results.iter().any(|r| failed_this_run(&r.attempt)))
        {
            return Some("execution_failed");
        }
        return Some("input_needed");
    }
    if goal.status == ReadyForReview {
        return Some("acceptance_needed");
    }
    if goal.status == Paused {
        return Some("input_needed");
    }
    if run.is_some_and(|j| {
        j.failed() && (goal.status == Running || goal.updated_at <= j.requested_at)
    }) {
        return Some("execution_failed");
    }
    if run.is_some_and(|j| {
        (goal.status == Running || j.terminal.is_none())
            && matches!(j.state.as_str(), "missing" | "unavailable")
    }) {
        return Some("inspect_execution");
    }
    None
}

pub(crate) async fn follow(
    store: &Store,
    id: &str,
    name: Option<&str>,
    json_output: bool,
) -> Result<()> {
    let goal = store.load(id)?;
    let snapshot = Snapshot::load(store, std::slice::from_ref(&goal)).await?;
    let jobs = &snapshot.jobs[id];
    let job = match name {
        Some(name) => Some(
            jobs.iter()
                .find(|j| j.name == name)
                .context("that job was not recorded on this goal")?,
        ),
        None => jobs.iter().rev().find(|j| j.live()).or(jobs.last()),
    };
    if let Some(job) = job.filter(|j| j.live()) {
        if json_output {
            println!("{}", json!({"goal":id,"job":job}));
        } else {
            // The unique request name continues to identify the job if a short address is reused.
            let status = job
                .location
                .command()
                .args(["attach", "--", &job.name])
                .status()
                .await
                .context("attach to the Core job")?;
            ensure!(
                status.success(),
                "attach exited with {status}; use hgm follow {id} to refresh"
            );
        }
        return Ok(());
    }
    let packet = crate::packet::build(store, &goal)?;
    if json_output {
        println!("{}", json!({"goal":id,"job":job,"packet":packet}));
    } else {
        if let Some(job) = job {
            println!(
                "{} {} in {}: {}. Timeline: hgm log {id}",
                job.operation, job.name, job.location.session, job.state
            );
            if let Some(detail) = &job.detail {
                println!("{}", crate::view::terminal_text(detail));
            }
        }
        println!("{}", crate::packet::render(&packet));
    }
    Ok(())
}

// Core events invalidate the snapshot. A periodic reconciliation also picks up
// HGM-only changes (manual completion, new dispatch sessions and acceptance).
pub(crate) struct Changes {
    workers: BTreeMap<Location, JoinHandle<()>>,
    tx: mpsc::Sender<()>,
    rx: mpsc::Receiver<()>,
}
impl Changes {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel(1);
        Self {
            workers: BTreeMap::new(),
            tx,
            rx,
        }
    }
    pub fn subscribe(&mut self, snapshot: &Snapshot) {
        self.workers.retain(|location, task| {
            if snapshot.locations.contains(location) {
                return true;
            }
            task.abort();
            false
        });
        for location in &snapshot.locations {
            self.workers.entry(location.clone()).or_insert_with(|| {
                let location = location.clone();
                let changed = self.tx.clone();
                tokio::spawn(async move {
                    loop {
                        let _ = listen(&location, &changed).await;
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                })
            });
        }
    }
    pub async fn wait(&mut self) {
        let _ = tokio::time::timeout(Duration::from_secs(5), self.rx.recv()).await;
    }
}
impl Drop for Changes {
    fn drop(&mut self) {
        for worker in self.workers.values() {
            worker.abort();
        }
    }
}

async fn listen(location: &Location, changed: &mpsc::Sender<()>) -> Result<()> {
    let mut child = location
        .command()
        .args(["events", "--json", "--label", "hgm=job"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut lines =
        BufReader::new(child.stdout.take().context("missing Core event stream")?).lines();
    let _ = changed.try_send(());
    while lines.next_line().await?.is_some() {
        let _ = changed.try_send(());
    }
    child.wait().await?;
    Ok(())
}
