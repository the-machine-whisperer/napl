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

#[test]
fn the_sync_token_reaches_napl_sync_push_alone_and_no_output() {
    let rig = rig("ci-action-sync-token");
    let tool = |name: &str, body: &str| {
        let path = rig.dir.root.join("bin").join(name);
        write(&path, &format!("#!/usr/bin/env bash\n{body}"));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    tool(
        "napl-sync",
        "printf '%s|%s|%s|%s|%s\\n' \"$*\" \"${NAPL_SYNC_TOKEN-unset}\" \"${SYNC_TOKEN-unset}\" \"${NAPL_SYNC_SERVER-unset}\" \"${SYNC_SERVER-unset}\" >>\"$FAKE_GH/sync\"\n[ \"${NAPL_SYNC_SERVER-}\" != https://other.example.org ]\n",
    );
    tool(
        "napl",
        &format!("env >>\"$FAKE_GH/others\"\nexec '{NAPL}' \"$@\"\n"),
    );
    tool(
        "git",
        "env >>\"$FAKE_GH/others\"\nPATH=\"${PATH#*:}\" exec git \"$@\"\n",
    );
    let land = |token: &str, server: &str| {
        let output = rig.script(
            "land.sh",
            &[
                ("NAPL_SYNC", "true"),
                ("SYNC_TOKEN", token),
                ("SYNC_SERVER", server),
            ],
        );
        assert!(
            !text(&output).contains("project-secret"),
            "{}",
            text(&output)
        );
        output
    };

    let present = land("project-secret", "https://sync.example.org");
    assert!(present.status.success(), "{}", text(&present));
    let without_token = land("", "");
    assert!(without_token.status.success(), "{}", text(&without_token));
    let missing = land("project-secret", "");
    assert_eq!(missing.status.code(), Some(1), "{}", text(&missing));
    assert!(
        text(&missing).contains("::error::sync-token needs sync-server"),
        "{}",
        text(&missing)
    );
    let different = land("project-secret", "https://other.example.org");
    assert!(!different.status.success(), "{}", text(&different));
    assert_eq!(
        read(&rig.fake().join("sync")),
        "push|project-secret|unset|https://sync.example.org|unset\n\
         push|unset|unset|unset|unset\n\
         push|project-secret|unset|https://other.example.org|unset\n"
    );
    let others = read(&rig.fake().join("others"));
    assert!(
        others.contains("RUNNER_TEMP=")
            && !others.contains("project-secret")
            && !others.contains("sync.example.org"),
        "{others}"
    );

    let action = read(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../action/action.yml"));
    let uses: Vec<&str> = action
        .lines()
        .filter(|line| line.contains("inputs.sync-token") || line.contains("inputs.sync-server"))
        .collect();
    assert_eq!(
        uses,
        [
            "        SYNC_TOKEN: ${{ inputs.sync-token }}",
            "        SYNC_SERVER: ${{ inputs.sync-server }}",
        ]
    );
    let landing = action.split("\n    - name: ").last().unwrap();
    assert!(
        uses.iter().all(|line| landing.contains(line)) && landing.contains("scripts/land.sh"),
        "{landing}"
    );
}

#[test]
#[cfg(target_os = "linux")]
fn install_napl_takes_napl_sync_from_the_same_release_only_with_sync_and_its_sha256() {
    let rig = rig("ci-action-install");
    let curl = rig.dir.root.join("bin/curl");
    write(
        &curl,
        "#!/usr/bin/env bash\nfor last; do :; done\nprintf '%s\\n' \"$last\" >>\"$FAKE_GH/urls\"\nprintf 'binary' >\"$5\"\n",
    );
    std::fs::set_permissions(&curl, std::fs::Permissions::from_mode(0o755)).unwrap();
    let sha = "9a3a45d01531a20e89ac6ae10b0b0beb0492acd7216a368aa062d1a5fecaf9cd";
    let other = "0".repeat(64);
    let path_file = rig.dir.root.join("github-path");
    let installed = rig.dir.root.join("runner-temp/napl-bin/napl-sync");
    let install = |sync: &str, sync_sha: &str| {
        rig.script(
            "install-napl.sh",
            &[
                ("NAPL_VERSION", "v1.2.3"),
                ("NAPL_SHA256", sha),
                ("NAPL_SYNC", sync),
                ("NAPL_SYNC_SHA256", sync_sha),
                ("GITHUB_PATH", path_file.to_str().unwrap()),
            ],
        )
    };

    let output = install("false", "");
    assert!(output.status.success(), "{}", text(&output));
    assert!(!installed.exists());

    let output = install("true", "");
    assert!(!output.status.success() && text(&output).contains("sync-sha256"));

    let output = install("true", &other);
    assert!(!output.status.success() && text(&output).contains("sync-sha256"));

    std::fs::remove_file(rig.fake().join("urls")).unwrap();
    let output = install("true", sha);
    assert!(output.status.success(), "{}", text(&output));
    assert!(installed.exists());
    let urls = read(&rig.fake().join("urls"));
    assert!(
        urls.lines().count() == 2
            && urls
                .lines()
                .all(|url| url.contains("/releases/download/v1.2.3/"))
            && urls.contains("/napl-sync-"),
        "{urls}"
    );
}
