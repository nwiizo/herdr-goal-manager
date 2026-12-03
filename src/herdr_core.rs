//! Start HGM processes in the selected local Core session using structured argv.
use crate::store::Store;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::process::Command;

/// Best-effort lookup for an interactive launch. A shell can run HGM without Core.
pub(crate) async fn live_terminal(address: &str) -> Option<serde_json::Value> {
    let output = tokio::time::timeout(
        Duration::from_secs(2),
        Location::current()
            .ok()?
            .command()
            .args(["get", "--json", "--", address])
            .stdin(Stdio::null())
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let terminal: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
    (terminal["state"] == "live" && terminal["address"] == address).then_some(terminal)
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub(crate) struct Location {
    pub session: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub socket: Option<std::path::PathBuf>,
}

impl Location {
    pub fn current() -> Result<Self> {
        let raw = std::env::var("HC_SESSION").unwrap_or_default();
        let session = if raw.trim().is_empty() {
            "default"
        } else {
            raw.trim()
        }
        .to_owned();
        let socket = std::env::var_os("HC_SOCKET")
            .filter(|s| !s.is_empty())
            .map(std::path::absolute)
            .transpose()?;
        Ok(Self { session, socket })
    }

    pub fn command(&self) -> Command {
        let mut cmd = Command::new("hc");
        cmd.env("HC_SESSION", &self.session)
            .env_remove("HC_SOCKET")
            .env_remove("HC_TERMINAL_ID")
            .kill_on_drop(true);
        if let Some(socket) = &self.socket {
            cmd.env("HC_SOCKET", socket);
        }
        cmd
    }

    pub(crate) async fn launch(
        &self,
        store: &Store,
        cwd: &Path,
        name: &str,
        args: &[&str],
    ) -> Result<String> {
        let mut hc = self.command();
        if let Some(parent) = std::env::var_os("HC_TERMINAL_ID") {
            hc.env("HC_TERMINAL_ID", parent);
        }
        hc.args([
            "run",
            "--bg",
            "--outlive-parent",
            "--no-notify",
            "--label",
            "hgm=job",
            "--name",
            name,
            "--cwd",
        ])
        .arg(cwd)
        .arg("--")
        .arg(std::env::current_exe()?)
        .arg("--workspace")
        .arg(&store.workspace)
        .arg("--state-dir")
        .arg(&store.root)
        .args(args)
        .stdin(Stdio::null())
        .kill_on_drop(true);
        let output = tokio::time::timeout(Duration::from_secs(35), hc.output())
            .await
            .context("hc run timed out")?
            .context("start hc from herdr-core on PATH")?;
        ensure!(
            output.status.success(),
            "hc run: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        #[derive(Deserialize)]
        struct Terminal {
            address: String,
        }
        let terminal: Terminal =
            serde_json::from_slice(&output.stdout).context("read hc terminal address")?;
        ensure!(
            !terminal.address.is_empty(),
            "hc returned an empty terminal address"
        );
        Ok(terminal.address)
    }
}
