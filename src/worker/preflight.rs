//! `re worker --check TASK`: everything a run does before the worker starts (the worktree, the
//! profile, zwinger's grant check and the deny probes), then the cleanup. The worker never
//! starts and no provider is asked, so a host can prove its confinement without a model call.

use anyhow::{Context, Result};
use serde::Serialize;

use super::profile::Require;
use super::run::{Spec, prepare};
use super::worktree::Worktree;

/// What `--check` prints: whether the worker could start, and zwinger's answer for every
/// access asked about (the grants it must allow, the denied paths it must refuse).
#[derive(Debug, Serialize)]
pub struct Preflight {
    pub name: String,
    pub ok: bool,
    pub error: Option<String>,
    pub answers: Vec<Require>,
}

/// Prepare the worker as a run would, then remove the worktree, its branch and the worker's
/// directory, so a real run of the same task can follow.
pub async fn check(spec: &Spec) -> Result<Preflight> {
    let wt = Worktree::create(&spec.repo, &spec.workers_dir, &spec.name, &spec.base).await?;
    let dir = spec.workers_dir.join(format!("{}.d", spec.name));
    let prepared = match std::fs::create_dir(&dir) {
        Ok(()) => {
            let r = match dir.canonicalize() {
                Ok(d) => prepare(spec, &wt, &d).await,
                Err(e) => Err(e.into()),
            };
            // Only the directory this check made: an existing one is never touched.
            std::fs::remove_dir_all(&dir).context("worker: cannot remove its directory")?;
            r
        }
        Err(e) => Err(anyhow::Error::new(e).context("worker: cannot create its directory")),
    };
    wt.remove(false).await?;
    let name = spec.name.clone();
    Ok(match prepared {
        Ok(p) => Preflight {
            name,
            ok: true,
            error: None,
            answers: p.answers,
        },
        Err(e) => Preflight {
            name,
            ok: false,
            error: Some(format!("{e:#}")),
            answers: vec![],
        },
    })
}
