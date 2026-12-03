use anyhow::{Error, Result};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ReviewAgent {
    Claude,
    Codex,
}

impl ReviewAgent {
    pub(crate) fn try_from_name(name: &str) -> Result<Self> {
        Self::from_str(name, false).map_err(Error::msg)
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }

    pub(crate) fn read_only_args(self, work_dir: &Path, result: &Path) -> Vec<String> {
        match self {
            Self::Codex => vec![
                "exec".into(),
                "--ephemeral".into(),
                "--sandbox".into(),
                "read-only".into(),
                "--skip-git-repo-check".into(),
                "-C".into(),
                work_dir.display().to_string(),
                "-o".into(),
                result.display().to_string(),
                "-".into(),
            ],
            Self::Claude => vec![
                "-p".into(),
                "--permission-mode".into(),
                "dontAsk".into(),
                "--tools".into(),
                "Read,Grep,Glob".into(),
                "--settings".into(),
                r#"{"disableAllHooks":true}"#.into(),
                "--no-session-persistence".into(),
                "--disable-slash-commands".into(),
            ],
        }
    }
}
