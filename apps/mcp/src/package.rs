//! `package_game` / `package_status`: `lightgo package` for an LLM (`lg_package`).
//!
//! Packaging compiles the game in release: one to several minutes, far longer than an
//! MCP client waits for one tool call (and this server answers one request at a time over
//! stdio, so a blocking call would also freeze every other tool). So it is a **job**:
//! `package_game` starts it on a background thread (`lg_package::Job`) and returns a job
//! id at once; `package_status` reports the step, the newest build lines, warnings and,
//! when finished, the folder and its files. `package_status` may wait up to
//! [`MAX_WAIT_SECS`] for the job to finish, so a client can poll a handful of times
//! instead of hundreds.

use std::path::Path;
use std::time::{Duration, Instant};

use lg_package::{ArchiveKind, Job, JobState, PackageOptions, TargetOs};
use serde_json::{Value, json};

/// Longest `wait_secs` accepted (keeps one call under common client timeouts).
pub const MAX_WAIT_SECS: f64 = 50.0;

/// `package_game {target?, server?, all_assets?, archive?, out?}`: start a job.
///
/// # Errors
/// Bad arguments (message for the LLM).
pub fn start(root: &Path, args: &Value, jobs: &mut Vec<Job>) -> Result<Value, String> {
    if jobs.iter().any(Job::running) {
        return Err(
            "a packaging job is already running: wait for it with package_status".into(),
        );
    }
    let target = match args["target"].as_str() {
        None => TargetOs::Host,
        Some(t) => TargetOs::from_name(t).ok_or("target must be \"linux\" or \"windows\"")?,
    };
    let archive = match args["archive"].as_str() {
        None | Some("none") => None,
        Some(a) => Some(ArchiveKind::from_name(a).ok_or("archive must be \"zip\" or \"tar.gz\"")?),
    };
    // Only inside the project: tools may write only there.
    let out = args["out"].as_str().unwrap_or("dist");
    let out_rel = lg_package::assets::normalize(out)
        .ok_or("out must be a folder inside the project, e.g. \"dist\"")?;
    let opts = PackageOptions {
        project: root.to_owned(),
        out: Some(root.join(out_rel)),
        target,
        server: args["server"].as_bool().unwrap_or(false),
        all_assets: args["all_assets"].as_bool().unwrap_or(false),
        archive,
        ..PackageOptions::default()
    };
    jobs.push(Job::spawn(opts));
    let id = jobs.len();
    Ok(json!({
        "job": id,
        "state": "running",
        "note": "Building in release takes 1-10 minutes. Call package_status {job, wait_secs: 30} until state is done or failed.",
    }))
}

/// `package_status {job?, wait_secs?}`.
///
/// # Errors
/// Unknown job.
pub fn status(args: &Value, jobs: &[Job]) -> Result<Value, String> {
    let id = args["job"]
        .as_u64()
        .map_or(jobs.len(), |j| usize::try_from(j).unwrap_or(0));
    let job = id
        .checked_sub(1)
        .and_then(|i| jobs.get(i))
        .ok_or("no such job: start one with package_game")?;
    let wait = args["wait_secs"]
        .as_f64()
        .unwrap_or(0.0)
        .clamp(0.0, MAX_WAIT_SECS);
    let until = Instant::now() + Duration::from_secs_f64(wait);
    while job.running() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(200));
    }
    let st = job.status();
    let tail: Vec<&String> = st.log.iter().rev().take(25).rev().collect();
    let mut out = json!({
        "job": id,
        "step": st.step,
        "seconds": st.seconds.round(),
        "warnings": st.warnings,
        "log_tail": tail,
    });
    match &st.state {
        JobState::Running => out["state"] = "running".into(),
        JobState::Done(r) => {
            out["state"] = "done".into();
            out["folder"] = r.folder.display().to_string().into();
            out["archive"] = r.archive.as_ref().map(|a| a.display().to_string()).into();
            out["bytes"] = r.bytes.into();
            out["files"] = r.files.clone().into();
        }
        JobState::Failed(e) => {
            out["state"] = "failed".into();
            out["error"] = e.clone().into();
        }
    }
    Ok(out)
}
