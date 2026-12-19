//! Cases fetched ahead of the run, so the machine that runs the eval needs no GitHub token.
//!
//! `re eval PLAN.yaml --fetch` writes one `run-<id>.json` per case into the plan's `saved`
//! directory: the scrubbed logs and the scrubbed fix, through the same [`fetch`] code the
//! worker uses (REQ-EVAL-003). The run then reads them, after asking GitHub without a token
//! whether the repository is still public (REQ-WORKER-001).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use super::run::Case;
use crate::worker::fetch::{self, Fetched, FixPr, Source};

/// One case: the failed run's logs and the fix, both scrubbed.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Saved {
    pub case: Case,
    pub fix: FixPr,
    pub run: Fetched,
}

/// Read `case` from GitHub. The fix first: it is small, and a case without one is no case.
pub async fn fetch_case(source: &Source, case: &Case) -> Result<Saved> {
    Ok(Saved {
        case: case.clone(),
        fix: fetch::fix_pr(source, &case.repo, case.fix_pr).await?,
        run: fetch::fetch(source, &case.repo, case.run_id).await?,
    })
}

fn file(dir: &Path, case: &Case) -> PathBuf {
    dir.join(format!("run-{}.json", case.run_id))
}

/// Write `saved` into `dir`; a file that is already there is never replaced.
pub fn write(dir: &Path, saved: &Saved) -> Result<PathBuf> {
    use std::io::Write;
    let path = file(dir, &saved.case);
    let text = serde_json::to_vec_pretty(saved)?;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .and_then(|mut f| f.write_all(&text))
        .with_context(|| format!("cannot write {}", path.display()))?;
    Ok(path)
}

/// Read `case` back from `dir`; refused when the file is for another case.
pub fn read(dir: &Path, case: &Case) -> Result<Saved> {
    let path = file(dir, case);
    let text = std::fs::read(&path).with_context(|| format!("cannot read {}", path.display()))?;
    let saved: Saved = serde_json::from_slice(&text).with_context(|| path.display().to_string())?;
    let run = &saved.run;
    if saved.case != *case || run.repo != case.repo || run.run_id != case.run_id {
        bail!("{} is not the plan's case", path.display());
    }
    Ok(saved)
}
