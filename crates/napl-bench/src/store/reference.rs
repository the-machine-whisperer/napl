use super::fsx;
use super::generate;
use super::script::Script;
use crate::sandbox::{Ran, Sandbox};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

const MARKER: &str = "reference.json";

#[derive(Clone, Copy)]
pub struct Size {
    pub modules: usize,
    pub covered_lines: usize,
    pub transitions: usize,
    pub seed: u64,
}

pub struct Reference {
    pub workspace: PathBuf,
    pub seconds: f64,
    pub reused: bool,
}

fn expected(size: Size) -> Value {
    json!({
        "modules": size.modules,
        "coveredLines": size.covered_lines,
        "transitions": size.transitions,
        "seed": size.seed,
    })
}

fn reusable(dir: &Path, size: Size) -> Option<f64> {
    let marker: Value = serde_json::from_slice(&fs::read(dir.join(MARKER)).ok()?).ok()?;
    let seconds = marker["seconds"].as_f64()?;
    (marker["size"] == expected(size)).then_some(seconds)
}

fn must(ran: Result<Ran, String>, what: &str) -> Result<Ran, String> {
    let ran = ran?;
    if ran.code == Some(0) {
        Ok(ran)
    } else {
        Err(ran.failure(what))
    }
}

pub fn reference_workspace(
    sandbox: &Sandbox,
    bin: &Path,
    dir: &Path,
    size: Size,
) -> Result<Reference, String> {
    let workspace = dir.join("ws");
    if let Some(seconds) = reusable(dir, size) {
        return Ok(Reference {
            workspace,
            seconds,
            reused: true,
        });
    }
    if workspace.exists() {
        return Err(format!(
            "{} holds a workspace that is unfinished or of another size",
            dir.display()
        ));
    }
    let started = Instant::now();
    let (mut script, initial) = Script::new(
        size.modules,
        size.covered_lines,
        size.transitions,
        size.seed,
    );
    fsx::write_tree(dir, &initial).map_err(|error| error.to_string())?;
    fs::create_dir_all(workspace.join(".napl")).map_err(|error| error.to_string())?;
    let napl = |args: &[&str]| {
        must(
            sandbox.run(bin, args, &workspace, b""),
            &format!("napl {}", args.join(" ")),
        )
    };
    napl(&["init"])?;
    let gc_every = napl(&["gc"])?.json()["schedule"]["gcEvery"]
        .as_u64()
        .filter(|every| *every > 0);
    for name in script.module_names() {
        let map = dir.join("attr").join(format!("{name}.yaml"));
        let map = map.to_string_lossy().into_owned();
        napl(&["add", "--module", &name, "--attribution", &map])?;
    }
    napl(&["commit"])?;
    eprintln!(
        "napl-bench: populated {} modules in {:.0}s",
        size.modules,
        started.elapsed().as_secs_f64()
    );
    while let Some(amendment) = script.advance() {
        fsx::write_tree(dir, &amendment.files).map_err(|error| error.to_string())?;
        let map = dir.join(generate::map_path(amendment.step));
        let map_text = map.to_string_lossy().into_owned();
        let mut add = vec!["add", "--module", amendment.module.as_str()];
        if amendment.kind.needs_affirmation() {
            add.extend(["--attribution", map_text.as_str()]);
        }
        napl(&add)?;
        let installed = napl(&["commit"])?.json()["installed"].as_u64();
        if installed != Some(1) {
            return Err(format!(
                "transition {} installed {installed:?} records instead of 1",
                amendment.step
            ));
        }
        let _ = fs::remove_file(&map);
        let step = amendment.step as u64;
        if gc_every.is_some_and(|every| step.is_multiple_of(every)) {
            napl(&["gc", "--apply"])?;
        }
        if step.is_multiple_of(100) {
            eprintln!(
                "napl-bench: transition {step}/{} after {:.0}s",
                size.transitions,
                started.elapsed().as_secs_f64()
            );
        }
    }
    let seconds = started.elapsed().as_secs_f64();
    let marker = json!({"size": expected(size), "seconds": seconds});
    fs::write(dir.join(MARKER), marker.to_string()).map_err(|error| error.to_string())?;
    Ok(Reference {
        workspace,
        seconds,
        reused: false,
    })
}
