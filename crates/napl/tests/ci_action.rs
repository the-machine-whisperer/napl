//! The composite action's scripts, run on real git repositories with a stand-in
//! `gh`, against a bare remote.

#![cfg(unix)]

mod common;
#[path = "common/repo.rs"]
mod repo;

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Output;

use common::{read, scratch, write, Scratch};
use repo::{approve, commit_all, git, land, run, workspace, NAPL, PRICING, PROMPT};
use serde_json::{json, Value};

const GH: &str = r#"#!/usr/bin/env bash
printf '%s\n' "$*" >>"$FAKE_GH/calls"
printf '%s\n' "${PUSH_TOKEN:-none}" >>"$FAKE_GH/leaked"
body=""
for arg in "$@"; do
  case "$arg" in body=@*) body="${arg#body=@}" ;; esac
done
case "$*" in
"api --paginate repos/o/r/pulls?"*) cat "$FAKE_GH/pulls.json" ;;
"api --paginate repos/o/r/issues/"*) cat "$FAKE_GH/comments.json" ;;
"api --method POST "*) cp "$body" "$FAKE_GH/posted.md" ;;
"api --method PATCH "*) cp "$body" "$FAKE_GH/patched.md" ;;
*) exit 9 ;;
esac
"#;

struct Rig {
    dir: Scratch,
    remote: PathBuf,
    checkout: PathBuf,
}

impl Rig {
    fn workspace(&self) -> PathBuf {
        self.checkout.join("svc")
    }

    fn fake(&self) -> PathBuf {
        self.dir.root.join("fake")
    }

    fn posted(&self) -> String {
        read(&self.fake().join("posted.md"))
    }

    fn script(&self, name: &str, envs: &[(&str, &str)]) -> Output {
        let script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../action/scripts")
            .join(name);
        let path = format!(
            "{}:{}:{}",
            self.dir.root.join("bin").display(),
            Path::new(NAPL).parent().unwrap().display(),
            std::env::var("PATH").unwrap()
        );
        let fake = self.fake();
        let temp = self.dir.root.join("runner-temp");
        std::fs::create_dir_all(&temp).unwrap();
        let mut all = vec![
            ("PATH", path.as_str()),
            ("FAKE_GH", fake.to_str().unwrap()),
            ("RUNNER_TEMP", temp.to_str().unwrap()),
            ("NAPL_WORKSPACE", "svc"),
            ("GITHUB_REPOSITORY", "o/r"),
            ("GH_TOKEN", "read-token"),
        ];
        all.extend_from_slice(envs);
        run(
            &self.checkout,
            "bash",
            &[script.to_str().unwrap()],
            &all,
            "",
        )
    }
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn rig(label: &str) -> Rig {
    let dir = scratch(label);
    let checkout = dir.root.join("checkout");
    let remote = dir.root.join("remote.git");
    std::fs::create_dir_all(&checkout).unwrap();
    workspace(&checkout, "svc");
    git(
        &dir.root,
        &["init", "--quiet", "--bare", "-b", "main", "remote.git"],
    );
    git(
        &checkout,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&checkout, &["push", "--quiet", "origin", "main"]);
    let gh = dir.root.join("bin/gh");
    write(&gh, GH);
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    write(&dir.root.join("fake/comments.json"), "[]");
    Rig {
        dir,
        remote,
        checkout,
    }
}

fn diverge(rig: &Rig, branch: &str, on_branch: &str, on_main: (&str, &str)) -> String {
    let checkout = &rig.checkout;
    let ws = rig.workspace();
    let base = git(checkout, &["rev-parse", "HEAD"]);
    git(checkout, &["switch", "--quiet", "-c", branch]);
    approve(&ws, "shipping", on_branch);
    commit_all(checkout, "on the branch");
    git(checkout, &["push", "--quiet", "origin", branch]);
    let head = git(checkout, &["rev-parse", "HEAD"]);
    git(checkout, &["switch", "--quiet", "main"]);
    approve(&ws, on_main.0, on_main.1);
    commit_all(checkout, "on main");
    git(checkout, &["push", "--quiet", "origin", "main"]);
    write(
        &rig.fake().join("pulls.json"),
        &json!([
            {"number": 7, "head": {"ref": branch, "repo": {"full_name": "o/r"}}},
            {"number": 8, "head": {"ref": "main", "repo": {"full_name": "fork/r"}}},
        ])
        .to_string(),
    );
    assert_ne!(base, head);
    head
}

fn tip(rig: &Rig, branch: &str) -> String {
    git(&rig.remote, &["rev-parse", branch])
}

#[test]
fn update_branch_comments_without_a_credential_and_pushes_the_repair_with_one() {
    let rig = rig("ci-action-update");
    let branch = "feature/$(touch${IFS}pwned)";
    let head = diverge(
        &rig,
        branch,
        "Express orders ship the same day.",
        ("returns", "Refunds take five days."),
    );

    let output = rig.script("update-branch.sh", &[("BASE_BRANCH", "main")]);
    assert!(output.status.success(), "{}", text(&output));
    assert_eq!(
        tip(&rig, branch),
        head,
        "nothing is pushed without a credential"
    );
    let posted = rig.posted();
    assert!(
        posted.starts_with("<!-- napl:update-branch -->\n"),
        "{posted}"
    );
    assert!(
        posted.contains("this job has no push credential"),
        "{posted}"
    );
    assert!(posted.contains("git merge 'origin/main'"), "{posted}");
    assert!(
        posted.contains(
            "napl merge --repair-head --theirs \"$(git show MERGE_HEAD:svc/.napl/store/HEAD)\""
        ),
        "{posted}"
    );
    assert!(
        !read(&rig.fake().join("calls")).contains("issues/8"),
        "a fork is left alone"
    );

    let output = rig.script(
        "update-branch.sh",
        &[("BASE_BRANCH", "main"), ("PUSH_TOKEN", "push-secret")],
    );
    assert!(output.status.success(), "{}", text(&output));
    assert!(!rig.checkout.join("pwned").exists() && !rig.workspace().join("pwned").exists());
    assert!(
        !read(&rig.fake().join("leaked")).contains("push-secret"),
        "gh never sees the push token"
    );
    assert_ne!(tip(&rig, branch), head, "{}", text(&output));
    let fresh = rig.dir.root.join("fresh");
    git(
        &rig.dir.root,
        &["clone", "--quiet", rig.remote.to_str().unwrap(), "fresh"],
    );
    git(&fresh, &["switch", "--quiet", branch]);
    let parents = git(&fresh, &["rev-list", "--parents", "-n", "1", "HEAD"]);
    assert_eq!(
        parents.split_whitespace().count(),
        3,
        "a merge commit: {parents}"
    );
    let brought = git(&fresh, &["diff", "--name-only", "HEAD^1", "HEAD"]);
    assert!(
        brought
            .lines()
            .all(|path| path.starts_with("svc/.napl/store/") || path == format!("svc/{PROMPT}")),
        "{brought}"
    );
    assert!(
        !brought.contains("/locks/")
            && !brought.contains("/tmp/")
            && !brought.contains("/markers/"),
        "{brought}"
    );
    let ws = fresh.join("svc");
    let fsck = run(&ws, NAPL, &["fsck"], &[], "");
    assert!(fsck.status.success(), "{}", text(&fsck));
    let head_file = read(&ws.join(".napl/store/HEAD"));
    let shown = run(&ws, NAPL, &["show", head_file.trim()], &[], "");
    let shown: Value = serde_json::from_slice(&shown.stdout).unwrap();
    assert_eq!(
        shown["body"]["parents"].as_array().map(Vec::len),
        Some(2),
        "{shown}"
    );
}

#[test]
fn update_branch_pushes_nothing_when_other_files_conflict() {
    let rig = rig("ci-action-conflict");
    let head = diverge(
        &rig,
        "feature",
        "Express orders ship the same day.",
        ("shipping", "Express orders ship the next day."),
    );
    let output = rig.script(
        "update-branch.sh",
        &[("BASE_BRANCH", "main"), ("PUSH_TOKEN", "push-secret")],
    );
    assert!(output.status.success(), "{}", text(&output));
    assert_eq!(tip(&rig, "feature"), head);
    assert!(
        rig.posted().contains("other files conflict too"),
        "{}",
        rig.posted()
    );
}

#[test]
fn the_pull_request_scripts_comment_once_and_report_each_check() {
    let rig = rig("ci-action-pr");
    let checkout = &rig.checkout;
    let base = git(checkout, &["rev-parse", "HEAD"]);
    approve(
        &rig.workspace(),
        "shipping",
        "Express orders ship the same day.",
    );
    let approved = commit_all(checkout, "approved");
    let pull_request = |head: &str, script: &str| {
        rig.script(
            script,
            &[
                ("PR_BASE_SHA", base.as_str()),
                ("PR_HEAD_SHA", head),
                ("PR_NUMBER", "7"),
            ],
        )
    };

    let output = pull_request(&approved, "intent-diff.sh");
    assert!(output.status.success(), "{}", text(&output));
    assert!(
        rig.posted().contains("Express orders ship the same day."),
        "{}",
        rig.posted()
    );
    write(
        &rig.fake().join("comments.json"),
        &json!([{"id": 99, "user": {"type": "Bot"}, "body": "<!-- napl:intent-diff -->\nold"}])
            .to_string(),
    );
    let output = pull_request(&approved, "intent-diff.sh");
    assert!(output.status.success(), "{}", text(&output));
    assert!(
        rig.fake().join("patched.md").exists(),
        "the comment is updated, not repeated"
    );
    assert!(read(&rig.fake().join("calls")).contains("repos/o/r/issues/comments/99"));

    for script in ["spec-sync.sh", "drift.sh", "land.sh"] {
        let output = pull_request(&approved, script);
        assert!(output.status.success(), "{script}: {}", text(&output));
    }

    let ws = rig.workspace();
    write(
        &ws.join(PROMPT),
        &PRICING.replace("within 30 days", "within 14 days"),
    );
    land(&ws, "pricing");
    let unapproved = commit_all(checkout, "unapproved");
    let output = pull_request(&unapproved, "spec-sync.sh");
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert!(
        text(&output).contains("::error::napl spec sync: transition-undecided, pricing"),
        "{}",
        text(&output)
    );

    let output = pull_request(&approved, "spec-sync.sh");
    assert!(
        !output.status.success(),
        "a checkout that is not the head is refused"
    );
}

#[test]
fn the_spec_sync_script_names_the_merge_base_so_only_a_new_spec_file_fails() {
    let rig = rig("ci-action-unrecorded");
    let checkout = &rig.checkout;
    let spec = |module: &str| {
        write(
            &rig.workspace()
                .join(format!("crates/{module}/{module}.napl")),
            &format!("---\nmodule: {module}\nkind: spec\n---\n# {module}\n\n{module} exist.\n"),
        );
        commit_all(checkout, module)
    };
    let base = spec("gifts");
    write(&checkout.join("notes.txt"), "something else\n");
    let other = commit_all(checkout, "something else");
    let sync = |head: &str| {
        rig.script(
            "spec-sync.sh",
            &[("PR_BASE_SHA", base.as_str()), ("PR_HEAD_SHA", head)],
        )
    };

    let output = sync(&other);
    assert!(output.status.success(), "{}", text(&output));
    assert!(
        text(&output).contains("::warning::napl spec sync: spec-new, gifts"),
        "{}",
        text(&output)
    );

    let added = spec("returns");
    let output = sync(&added);
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert!(
        text(&output).contains("::error::napl spec sync: spec-new, returns"),
        "{}",
        text(&output)
    );
}
