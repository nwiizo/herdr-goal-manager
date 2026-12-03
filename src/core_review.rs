//! A Core terminal owns one reviewer process. Only HGM writes review evidence.
use crate::{
    review::{Finding, Verdict, record_verdict},
    review_agent::ReviewAgent,
    store::Store,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    fs::File,
    io::Read,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::process::Command;

#[derive(Serialize)]
pub(crate) struct Receipt {
    pub review: String,
    reviewer: String,
    status: &'static str,
    pub terminal: String,
    core: crate::herdr_core::Location,
}

pub(crate) async fn start(
    store: &Store,
    id: &str,
    text: &str,
    agent: Option<ReviewAgent>,
) -> Result<Receipt> {
    ensure!(
        (1..=crate::admission::ASSIGNMENT_WORD_BUDGET).contains(&crate::model::word_units(text)),
        "describe what to review in 1..{} words",
        crate::admission::ASSIGNMENT_WORD_BUDGET
    );
    let goal = store.load(id)?;
    let cwd = goal.work_dir()?;
    let digest = crate::fingerprint::digest(cwd)?;
    let config = crate::config::load(&store.workspace)?;
    let events = store.events(id)?;
    let workers = crate::review::worker_providers(&events);
    let path = std::env::var_os("PATH").context("set PATH to the reviewer CLI")?;
    let executable = |agent: ReviewAgent| {
        std::env::split_paths(&path)
            .map(|dir| dir.join(agent.name()))
            .find(|file| {
                std::fs::metadata(file)
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            })
    };
    let (agent, program) = match agent {
        Some(agent) => (agent, executable(agent).with_context(|| format!("{} is not executable on PATH", agent.name()))?),
        None => [ReviewAgent::Claude, ReviewAgent::Codex].into_iter()
            .filter(|candidate| !workers.contains(candidate.name()))
            .find_map(|candidate| executable(candidate).map(|program| (candidate, program)))
            .context("no independent reviewer available: install claude or codex from a provider that did not work on this goal, or select an installed provider with --agent")?,
    };
    let name = agent.name();
    let program = std::path::absolute(program)?;
    let context = std::env::var_os("HGM_CONTEXT")
        .map(|_| crate::binding::session(store).map(|s| s.key()))
        .transpose()?;
    let location = crate::herdr_core::Location::current()?;
    let review = format!("r-{}", &uuid::Uuid::new_v4().simple().to_string()[..24]);
    let reviewer = format!("core/{name}");
    let dir = store.run_directory(&review)?;
    let prompt = format!(
        "Review the actual files and diff in {}. Work read-only.\nWhat to review: {text}\nGoal: {}\nAcceptance: {}\nInvariants: {}\nOut of scope: {}\n\
         Report one JSON object, with verdict (approve or revise) and findings (an array). \
         For each finding give severity (blocking or advisory), where, issue and evidence. \
         A blocking finding needs a specific failing command or incorrect line. Choose revise exactly when there is a blocking finding. \
         With no findings return {{\"verdict\":\"approve\",\"findings\":[]}}. Return only JSON.",
        cwd.display(),
        goal.spec.objective,
        goal.spec.acceptance.join("\n"),
        goal.spec.invariants.join("\n"),
        goal.spec.out_of_scope.join("\n")
    );
    std::fs::write(dir.join("prompt.txt"), prompt)?;
    store.record(
        id,
        "review_requested",
        json!({"review": review, "reviewer": reviewer,
        "agent": agent, "backend": "core", "core":location, "digest": digest, "contract": crate::fingerprint::review_contract(&goal)?, "text": text, "program": program,
        "cwd": cwd, "manager_context": context, "model": config.model(name)}),
    )?;

    let result = location
        .launch(store, cwd, &review, &["core-review-worker", id, &review])
        .await;
    let address = match result {
        Ok(address) => address,
        Err(error) => {
            store.record(
                id,
                "review_delivery",
                json!({"review": review, "reviewer": reviewer,
                "delivery": "unconfirmed", "reason": error.to_string()}),
            )?;
            anyhow::bail!(
                "Core did not confirm launch of {review}: {error:#}. Inspect hc get {review} and hgm log {id} before retrying"
            );
        }
    };
    store.record(
        id,
        "review_dispatched",
        json!({"review": review, "backend":"core", "terminal": address, "core":location}),
    )?;
    Ok(Receipt {
        review,
        reviewer,
        status: "requested",
        terminal: address,
        core: location,
    })
}

#[derive(Deserialize)]
struct Request {
    program: PathBuf,
    agent: ReviewAgent,
    cwd: PathBuf,
    model: Option<String>,
    manager_context: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Report {
    verdict: Verdict,
    findings: Vec<Finding>,
}

pub(crate) async fn work(store: &Store, id: &str, review: &str) -> Result<()> {
    let terminal = std::env::var("HC_TERMINAL_ID")
        .context("run this worker in its requested Core terminal")?;
    let event = store
        .events(id)?
        .into_iter()
        .find(|e| {
            e.kind == "review_requested"
                && e.detail["backend"] == "core"
                && e.detail["review"] == review
        })
        .context("no matching Core review request")?;
    let request: Request = serde_json::from_value(event.detail)?;
    let dir = store.run_path(review)?;
    File::create_new(dir.join("started"))
        .context("review already started or its run directory is unavailable")?;
    let result = async {
        store.record(
            id,
            "review_started",
            json!({"review":review,"terminal":terminal}),
        )?;
        ensure!(
            store.load(id)?.work_dir()? == request.cwd,
            "the goal checkout changed before review"
        );
        let report = run_provider(&request, &dir).await?;
        let agent = request.agent.name();
        let reviewer = format!("core/{agent}");
        let (_, current) = record_verdict(
            store,
            id,
            review,
            &reviewer,
            Some(agent),
            report.verdict,
            report.findings,
        )?;
        Ok::<_, anyhow::Error>(format!(
            "review {review}: {:?}, current at submission: {current}",
            report.verdict
        ))
    }
    .await;
    let note = match &result {
        Ok(note) => note.clone(),
        Err(error) => {
            store.record(
                id,
                "review_failed",
                json!({"review":review, "terminal":terminal,"reason":error.to_string()}),
            )?;
            format!("review {review} failed: {error}")
        }
    };
    if let Some(context) = request.manager_context
        && let Err(error) = crate::roles::nudge_context(store, &context, id, &note)
    {
        eprintln!("Could not notify the watch: {error:#}");
    }
    println!("{note}");
    result.map(|_| ())
}

async fn run_provider(request: &Request, dir: &Path) -> Result<Report> {
    let result = dir.join("result.txt");
    let mut args = request.agent.read_only_args(&request.cwd, &result);
    if let Some(model) = &request.model {
        args.splice(1..1, ["--model".to_string(), model.clone()]);
    }
    let stdout = match request.agent {
        ReviewAgent::Codex => Stdio::inherit(),
        ReviewAgent::Claude => File::create_new(&result)?.into(),
    };
    let mut command = Command::new(&request.program);
    command
        .args(args)
        .current_dir(&request.cwd)
        .stdin(File::open(dir.join("prompt.txt"))?)
        .stdout(stdout)
        .stderr(Stdio::inherit())
        .process_group(0)
        .kill_on_drop(true);
    let mut hangup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
    let mut child = command.spawn().context("start the review provider")?;
    let group = crate::process::ProcessGroup::for_child(&child);
    let status = tokio::select! {
        status = tokio::time::timeout(Duration::from_secs(900), child.wait()) =>
            status.context("review timed out after 15 minutes")??,
        _ = hangup.recv() => anyhow::bail!("Core closed the review terminal"),
    };
    drop(group);
    ensure!(status.success(), "reviewer exited with {status}");
    let file = File::open(result).context("reviewer produced no final answer")?;
    let mut data = Vec::new();
    file.take(262145).read_to_end(&mut data)?;
    ensure!(data.len() <= 262144, "review result exceeds 256 KiB");
    serde_json::from_slice(&data).context("reviewer must return a JSON verdict and findings")
}
