use crate::binding::Existing;
use crate::{
    model::*,
    runner::{self, CommandExecutor},
    store::Store,
    view::{print_goal, print_list},
};
use anyhow::{Context, Result, bail, ensure};
use std::{io::Write, path::Path};

use crate::herdr_cli::call;
pub(crate) async fn open_panel(entrypoint: &str, state_root: &Path) -> Result<()> {
    ensure!(
        std::env::var("HERDR_ENV").as_deref() == Ok("1"),
        "open this action inside Herdr"
    );
    let raw =
        std::env::var("HERDR_PLUGIN_CONTEXT_JSON").context("Herdr plugin context is missing")?;
    let context: serde_json::Value =
        serde_json::from_str(&raw).context("parse Herdr plugin context")?;
    let workspace = context["focused_pane_cwd"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| context["workspace_cwd"].as_str())
        .context("Herdr did not provide a working directory")?;
    let workspace_id = context["workspace_id"]
        .as_str()
        .context("Herdr did not provide a workspace ID")?;
    let origin_pane = context["focused_pane_id"]
        .as_str()
        .context("invoking pane is missing")?;
    let origin = crate::supervision::capture_origin(origin_pane).await?;
    let target: crate::supervision::Target = serde_json::from_str(&origin)?;
    let label = tab_label(&target.tab).await.unwrap_or_default();
    if entrypoint == "panel" {
        ensure!(
            label != WATCH_TAB,
            "this is the Goal watch tab; open Goal Manager from the main tab"
        );
        match crate::binding::existing_manager(state_root, &target).await? {
            Some(Existing::Manager(manager)) => {
                return call(&["tab".into(), "focus".into(), manager.tab]).await;
            }
            Some(Existing::Helper(role)) => {
                bail!("this tab runs the {role} helper; open Goal Manager from the main tab")
            }
            None => {}
        }
    }
    if unnamed(&label)
        && let Err(error) = call(&["tab".into(), "rename".into(), target.tab, "main".into()]).await
    {
        eprintln!("Could not name the original tab: {error:#}");
    }
    let args = vec![
        "plugin".into(),
        "pane".into(),
        "open".into(),
        "--plugin".into(),
        "herdr-goal-manager".into(),
        "--entrypoint".into(),
        entrypoint.into(),
        "--workspace".into(),
        workspace_id.into(),
        "--placement".into(),
        "tab".into(),
        "--focus".into(),
        "--env".into(),
        format!("HGM_WORKSPACE={workspace}"),
        "--env".into(),
        format!("HGM_ORIGIN_JSON={origin}"),
        "--env".into(),
        format!("HGM_STATE_DIR={}", state_root.display()),
    ];
    call(&args).await
}

const PLUGIN_MANIFEST: &str = include_str!("../herdr-plugin.toml");

pub(crate) fn plugin_folder(dir: &Path) -> Result<serde_json::Value> {
    let executable = std::env::current_exe()?.canonicalize()?;
    let manifest = dir.join("herdr-plugin.toml");
    if let Ok(existing) = std::fs::read_to_string(&manifest) {
        ensure!(
            existing.contains("id = \"herdr-goal-manager\""),
            "{} belongs to another plugin; choose another folder with --dir",
            manifest.display()
        );
    }
    let release = dir.join("target/release");
    let binary = release.join("hgm");
    if let Ok(metadata) = std::fs::symlink_metadata(&binary) {
        ensure!(
            metadata.file_type().is_symlink(),
            "{} is an hgm build, not a link; that folder is already a plugin (link it as it is) or choose another folder with --dir",
            binary.display()
        );
    }
    std::fs::create_dir_all(&release).with_context(|| format!("create {}", release.display()))?;
    let temporary = release.join(format!(".hgm-{}", std::process::id()));
    let _ = std::fs::remove_file(&temporary);
    std::os::unix::fs::symlink(&executable, &temporary)?;
    std::fs::rename(&temporary, &binary)?;
    std::fs::write(&manifest, PLUGIN_MANIFEST)
        .with_context(|| format!("write {}", manifest.display()))?;
    Ok(serde_json::json!({
        "folder": dir,
        "binary": executable,
        "link": format!("herdr plugin link {}", crate::manager::quote(dir.as_os_str())),
    }))
}

fn unnamed(label: &str) -> bool {
    let label = label.trim();
    label.is_empty() || label.chars().all(|c| c.is_ascii_digit())
}
pub(crate) const WATCH_TAB: &str = "Goal watch";
async fn tab_label(tab: &str) -> Result<String> {
    let info = crate::herdr_cli::json_query(&["tab".into(), "get".into(), tab.into()]).await?;
    Ok(info["result"]["tab"]["label"]
        .as_str()
        .unwrap_or_default()
        .to_string())
}

pub(crate) async fn panel(store: &Store) -> Result<()> {
    if std::env::var("HGM_PLUGIN_PANEL").as_deref() == Ok("1")
        && let Ok(tab) = std::env::var("HERDR_TAB_ID")
        && let Err(error) = present_tab(&tab).await
    {
        eprintln!("Could not label manager tab: {error:#}");
    }
    println!("Herdr Goal Manager — {}", store.workspace.display());
    loop {
        let goals = store.list()?;
        println!();
        print_list(&goals);
        println!(
            "new | file <path> | watch [--needs-me] | show/run/resume/pause/cancel/packet <number> | follow <number> [job] | review <number> <request>"
        );
        println!(
            "complete <number> <task> <evidence> | confirm/accept <number> <evidence> | note <number> <guidance>"
        );
        println!("Enter: refresh | quit: close panel (Core jobs continue)");
        let Some(line) = input("hgm> ").await? else {
            return Ok(());
        };
        let line = line.trim();
        if matches!(line, "quit" | "q") {
            return Ok(());
        }
        if line.is_empty() {
            continue;
        }
        if let Err(error) = panel_command(store, &goals, line).await {
            eprintln!("{error:#}");
        }
    }
}

async fn present_tab(tab: &str) -> Result<()> {
    call(&[
        "tab".into(),
        "rename".into(),
        tab.into(),
        "Goal Manager".into(),
    ])
    .await?;
    call(&["tab".into(), "focus".into(), tab.into()]).await
}

async fn panel_command(store: &Store, goals: &[Goal], line: &str) -> Result<()> {
    if matches!(line, "watch" | "watch --needs-me") {
        println!("Live status. Press Enter to return to the board.");
        // Keep the pending stdin read until it completes; cancelling a blocking
        // read would steal the board's next command.
        let stop = input("");
        tokio::pin!(stop);
        tokio::select! {
            result = &mut stop => {result?;}
            result = crate::cli::status(store, true, false, true, line == "watch --needs-me", false) => {
                if let Err(error) = result {eprintln!("{error:#}");}
                stop.await?;
            }
        }
        return Ok(());
    }
    if line == "new" {
        let Some(objective) = input("Desired outcome: ").await? else {
            return Ok(());
        };
        let Some(criterion) = input("Acceptance criterion: ").await? else {
            return Ok(());
        };
        let goal = store.add(
            crate::config::goal_spec(
                &store.workspace,
                serde_json::json!({"objective": objective, "acceptance": [criterion]}),
            )?,
            crate::supervision::origin_terminal(store)?,
        )?;
        print_goal(&goal, store, false)?;
        println!("Created a human task. Import a goal file to configure automatic runners.");
        return Ok(());
    }
    let (operation, rest) = line
        .split_once(char::is_whitespace)
        .context("use an operation and goal number")?;
    let rest = rest.trim();
    if operation == "file" {
        let raw = serde_norway::from_str(
            &std::fs::read_to_string(store.workspace.join(rest)).context("read goal file")?,
        )
        .context("parse goal YAML")?;
        let spec = crate::config::goal_spec(&store.workspace, raw)?;
        let owner = crate::supervision::origin_terminal(store)?;
        return print_goal(&store.add(spec, owner)?, store, false);
    }
    let (index, rest) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let index: usize = index
        .parse()
        .context("goal number must be a positive integer")?;
    let goal = index
        .checked_sub(1)
        .and_then(|i| goals.get(i))
        .context("goal number is not in the displayed list")?;
    let result = match operation {
        "show" => store.load(&goal.id)?,
        "follow" => {
            return crate::core_jobs::follow(
                store,
                &goal.id,
                (!rest.trim().is_empty()).then_some(rest.trim()),
                false,
            )
            .await;
        }
        "packet" => return crate::packet::show(store, &goal.id, false),
        "confirm" => runner::confirm_goal(store, &goal.id, rest.trim()).await?,
        "pause" | "cancel" => {
            let control = if operation == "pause" {
                Control::Pause
            } else {
                Control::Cancel
            };
            let goal = store.update(&goal.id, |g| g.request(control))?;
            crate::watch::release_watches(store, &goal.id, "stopped_by_goal").await?;
            goal
        }
        "note" => store.update(&goal.id, |g| g.note(rest.trim().into()))?,
        "complete" => {
            let (task, evidence) = rest
                .trim()
                .split_once(char::is_whitespace)
                .context("complete needs a task ID and evidence")?;
            store.update(&goal.id, |g| {
                g.complete_manual(task, evidence.trim().into())
            })?
        }
        "accept" => runner::accept(store, &goal.id, rest.trim(), &CommandExecutor).await?,
        "review" => {
            let receipt = crate::core_review::start(store, &goal.id, rest.trim(), None).await?;
            println!(
                "Requested review {} in Core terminal {}.",
                receipt.review, receipt.terminal
            );
            return Ok(());
        }
        "run" | "resume" => {
            return crate::cli::RunArgs::for_goal(goal.id.clone())
                .dispatch_core(store, operation, false)
                .await;
        }
        _ => bail!("unknown operation: {operation}"),
    };
    print_goal(&result, store, false)
}

async fn input(prompt: &str) -> Result<Option<String>> {
    print!("{prompt}");
    std::io::stdout().flush()?;
    tokio::task::spawn_blocking(|| {
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line)? == 0 {
            return Ok(None);
        }
        Ok(Some(line.trim_end_matches(['\r', '\n']).to_string()))
    })
    .await
    .context("read panel input")?
}
