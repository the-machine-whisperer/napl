use crate::drift::corpus::Case;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;

const DIFF_OPTIONS: [&str; 5] = [
    "-M50%",
    "-C50%",
    "--inter-hunk-context=3",
    "--diff-algorithm=myers",
    "--indent-heuristic",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub status: char,
    pub old: String,
    pub new: String,
}

pub struct Facts {
    pub covered: BTreeMap<String, usize>,
    pub changed: HashMap<String, BTreeSet<usize>>,
}

fn command(clone: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .arg("--git-dir")
        .arg(clone)
        .args(["-c", "core.quotePath=off", "-c", "diff.renameLimit=100000"])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0");
    command
}

fn text_of(mut command: Command) -> Result<String, String> {
    let output = command
        .output()
        .map_err(|error| format!("cannot run git: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "git failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub fn entries(clone: &Path, base: &str, head: &str) -> Result<Vec<Entry>, String> {
    let mut run = command(clone);
    run.args([
        "diff",
        "--name-status",
        "-z",
        "-M50%",
        "-C50%",
        base,
        head,
        "--",
    ]);
    parse_entries(&text_of(run)?)
}

pub fn parse_entries(text: &str) -> Result<Vec<Entry>, String> {
    let mut fields = text.split('\0').filter(|field| !field.is_empty());
    let mut parsed = Vec::new();
    while let Some(status) = fields.next() {
        let kind = status.chars().next().ok_or("empty status field")?;
        let old = fields
            .next()
            .ok_or("name-status ends after a status")?
            .to_string();
        let new = if kind == 'R' || kind == 'C' {
            fields
                .next()
                .ok_or("name-status rename lacks its new path")?
                .to_string()
        } else {
            old.clone()
        };
        parsed.push(Entry {
            status: kind,
            old,
            new,
        });
    }
    Ok(parsed)
}

pub fn child_path(entries: &[Entry], file: &str) -> Option<String> {
    for entry in entries.iter().filter(|entry| entry.old == file) {
        match entry.status {
            'R' => return Some(entry.new.clone()),
            'D' => return None,
            _ => {}
        }
    }
    Some(file.to_string())
}

fn hunk_counts(header: &str) -> Option<(usize, usize, usize)> {
    let mut fields = header.split_whitespace().skip(1);
    let old = fields.next()?.strip_prefix('-')?;
    let new = fields.next()?.strip_prefix('+')?;
    let (_, old_len) = split_range(old)?;
    let (new_start, new_len) = split_range(new)?;
    Some((old_len, new_start, new_len))
}

fn split_range(field: &str) -> Option<(usize, usize)> {
    match field.split_once(',') {
        Some((start, len)) => Some((start.parse().ok()?, len.parse().ok()?)),
        None => Some((field.parse().ok()?, 1)),
    }
}

pub fn parse_changed(diff: &str) -> HashMap<String, BTreeSet<usize>> {
    let mut changed: HashMap<String, BTreeSet<usize>> = HashMap::new();
    let mut file: Option<String> = None;
    let mut old_left = 0usize;
    let mut new_left = 0usize;
    let mut cursor = 0usize;
    for line in diff.lines() {
        if old_left > 0 || new_left > 0 {
            match line.as_bytes().first() {
                Some(b'+') => {
                    if let Some(path) = &file {
                        changed.entry(path.clone()).or_default().insert(cursor);
                    }
                    cursor += 1;
                    new_left = new_left.saturating_sub(1);
                }
                Some(b'-') => old_left = old_left.saturating_sub(1),
                Some(b' ') => {
                    cursor += 1;
                    old_left = old_left.saturating_sub(1);
                    new_left = new_left.saturating_sub(1);
                }
                _ => {}
            }
            continue;
        }
        if let Some(path) = line.strip_prefix("+++ ") {
            file = path
                .strip_prefix("b/")
                .map(|name| name.trim_end_matches('\t').to_string());
        } else if line.starts_with("@@ ") {
            if let Some((old_len, new_start, new_len)) = hunk_counts(line) {
                old_left = old_len;
                new_left = new_len;
                cursor = new_start;
            }
        }
    }
    changed
}

pub fn read_blobs(
    clone: &Path,
    rev: &str,
    paths: &[String],
) -> Result<Vec<Option<Vec<u8>>>, String> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let mut run = command(clone);
    run.args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = run
        .spawn()
        .map_err(|error| format!("cannot run git: {error}"))?;
    let mut stdin = child.stdin.take().ok_or("git cat-file has no stdin")?;
    let stdout = child.stdout.take().ok_or("git cat-file has no stdout")?;
    let requests: String = paths.iter().map(|path| format!("{rev}:{path}\n")).collect();
    let blobs = thread::scope(|scope| {
        scope.spawn(move || stdin.write_all(requests.as_bytes()));
        let mut reader = BufReader::new(stdout);
        paths
            .iter()
            .map(|_| read_blob(&mut reader))
            .collect::<Result<Vec<_>, String>>()
    })?;
    child
        .wait()
        .map_err(|error| format!("git cat-file did not finish: {error}"))?;
    Ok(blobs)
}

fn read_blob(reader: &mut impl BufRead) -> Result<Option<Vec<u8>>, String> {
    let mut header = String::new();
    let read = reader
        .read_line(&mut header)
        .map_err(|error| format!("cannot read git cat-file: {error}"))?;
    if read == 0 {
        return Err("git cat-file ended early".to_string());
    }
    let header = header.trim_end();
    if header.ends_with(" missing") {
        return Ok(None);
    }
    let size: usize = header
        .rsplit(' ')
        .next()
        .and_then(|field| field.parse().ok())
        .ok_or_else(|| format!("unreadable git cat-file header `{header}`"))?;
    let mut body = vec![0u8; size + 1];
    reader
        .read_exact(&mut body)
        .map_err(|error| format!("cannot read git cat-file body: {error}"))?;
    body.truncate(size);
    Ok(Some(body))
}

pub fn count_lines(bytes: &[u8]) -> usize {
    let breaks = bytes.iter().filter(|byte| **byte == b'\n').count();
    match bytes.last() {
        Some(b'\n') | None => breaks,
        Some(_) => breaks + 1,
    }
}

pub fn facts(clone: &Path, case: &Case) -> Result<Facts, String> {
    let entries = entries(clone, &case.base, &case.head)?;
    let mut run = command(clone);
    run.args(["diff", "-U0"]).args(DIFF_OPTIONS).args([
        case.base.as_str(),
        case.head.as_str(),
        "--",
    ]);
    let mut changed = parse_changed(&text_of(run)?);
    let covered_paths: Vec<String> = case
        .claims
        .iter()
        .filter_map(|claim| child_path(&entries, &claim.file))
        .collect::<BTreeSet<String>>()
        .into_iter()
        .collect();
    let blobs = read_blobs(clone, &case.head, &covered_paths)?;
    let covered = covered_paths
        .iter()
        .zip(blobs)
        .filter_map(|(path, blob)| blob.map(|bytes| (path.clone(), count_lines(&bytes))))
        .collect();
    changed.retain(|path, _| covered_paths.contains(path));
    Ok(Facts { covered, changed })
}

fn plain_relative(path: &str) -> bool {
    Path::new(path)
        .components()
        .all(|component| matches!(component, Component::Normal(_)))
}

fn write_side(
    clone: &Path,
    rev: &str,
    paths: &BTreeSet<String>,
    root: &Path,
) -> Result<(), String> {
    let wanted: Vec<String> = paths
        .iter()
        .filter(|path| plain_relative(path))
        .cloned()
        .collect();
    let blobs = read_blobs(clone, rev, &wanted)?;
    for (path, blob) in wanted.iter().zip(blobs) {
        if let Some(bytes) = blob {
            let target = root.join(path);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)
                    .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
            }
            fs::write(&target, bytes)
                .map_err(|error| format!("cannot write {}: {error}", target.display()))?;
        }
    }
    Ok(())
}

pub fn materialise(clone: &Path, case: &Case, root: &Path) -> Result<(PathBuf, PathBuf), String> {
    let entries = entries(clone, &case.base, &case.head)?;
    let before: BTreeSet<String> = entries
        .iter()
        .filter(|entry| entry.status != 'A')
        .map(|entry| entry.old.clone())
        .collect();
    let after: BTreeSet<String> = entries
        .iter()
        .filter(|entry| entry.status != 'D')
        .map(|entry| entry.new.clone())
        .collect();
    let before_root = root.join("before");
    let after_root = root.join("after");
    fs::create_dir_all(&before_root)
        .map_err(|error| format!("cannot create {}: {error}", before_root.display()))?;
    fs::create_dir_all(&after_root)
        .map_err(|error| format!("cannot create {}: {error}", after_root.display()))?;
    write_side(clone, &case.base, &before, &before_root)?;
    write_side(clone, &case.head, &after, &after_root)?;
    Ok((before_root, after_root))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::process::Output;

    pub fn git_in(dir: &Path, args: &[&str]) -> Output {
        let output = Command::new("git")
            .current_dir(dir)
            .args([
                "-c",
                "user.name=rig",
                "-c",
                "user.email=rig@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    pub fn rev_of(dir: &Path, rev: &str) -> String {
        String::from_utf8(git_in(dir, &["rev-parse", rev]).stdout)
            .unwrap()
            .trim()
            .to_string()
    }

    pub fn commit_all(dir: &Path, message: &str) -> String {
        git_in(dir, &["add", "-A"]);
        git_in(dir, &["commit", "-q", "-m", message]);
        rev_of(dir, "HEAD")
    }

    pub fn bare_clone(work: &Path, into: &Path) {
        git_in(
            work,
            &[
                "clone",
                "-q",
                "--bare",
                work.to_str().unwrap(),
                into.to_str().unwrap(),
            ],
        );
    }

    #[test]
    fn name_status_records_parse_with_renames_and_copies() {
        let text = "M\0a.rs\0R095\0old.rs\0new.rs\0D\0gone.rs\0C080\0src.rs\0dst.rs\0A\0fresh.rs\0";
        let parsed = parse_entries(text).unwrap();
        assert_eq!(parsed.len(), 5);
        assert_eq!(
            parsed[1],
            Entry {
                status: 'R',
                old: "old.rs".to_string(),
                new: "new.rs".to_string()
            }
        );
        assert_eq!(child_path(&parsed, "old.rs"), Some("new.rs".to_string()));
        assert_eq!(child_path(&parsed, "gone.rs"), None);
        assert_eq!(child_path(&parsed, "a.rs"), Some("a.rs".to_string()));
        assert_eq!(child_path(&parsed, "src.rs"), Some("src.rs".to_string()));
        assert_eq!(
            child_path(&parsed, "untouched.rs"),
            Some("untouched.rs".to_string())
        );
    }

    #[test]
    fn a_zero_context_diff_yields_the_changed_lines_of_the_child() {
        let diff = "diff --git a/a.rs b/a.rs\nindex 1..2 100644\n--- a/a.rs\n+++ b/a.rs\n@@ -2,2 +2,3 @@ fn x\n-old one\n-old two\n+new one\n+new two\n+new three\n@@ -9 +10,0 @@\n-gone\n@@ -20,0 +22 @@\n+added\n";
        let changed = parse_changed(diff);
        assert_eq!(
            changed["a.rs"].iter().copied().collect::<Vec<_>>(),
            vec![2, 3, 4, 22]
        );
    }

    #[test]
    fn a_context_line_inside_a_merged_hunk_is_not_a_change() {
        let diff =
            "--- a/a.rs\n+++ b/a.rs\n@@ -3,4 +3,4 @@\n-one\n+uno\n same\n same too\n-two\n+dos\n";
        let changed = parse_changed(diff);
        assert_eq!(
            changed["a.rs"].iter().copied().collect::<Vec<_>>(),
            vec![3, 6]
        );
    }

    #[test]
    fn an_added_line_that_looks_like_a_file_header_stays_a_body_line() {
        let diff = "--- a/a.rs\n+++ b/a.rs\n@@ -0,0 +1,2 @@\n+++ b/b.rs\n+tail\n--- a/c.rs\n+++ b/c.rs\n@@ -1 +1 @@\n-x\n+y\n";
        let changed = parse_changed(diff);
        assert_eq!(
            changed["a.rs"].iter().copied().collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert_eq!(changed["c.rs"].iter().copied().collect::<Vec<_>>(), vec![1]);
        assert!(!changed.contains_key("b.rs"));
    }

    #[test]
    fn a_deleted_file_and_a_path_with_spaces_are_read() {
        let diff = "--- a/gone.rs\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-a\n-b\n--- a/my file.rs\n+++ b/my file.rs\t\n@@ -1 +1 @@\n-a\n+b\n\\ No newline at end of file\n";
        let changed = parse_changed(diff);
        assert!(!changed.contains_key("gone.rs"));
        assert_eq!(
            changed["my file.rs"].iter().copied().collect::<Vec<_>>(),
            vec![1]
        );
    }

    #[test]
    fn lines_are_counted_with_or_without_a_final_newline() {
        assert_eq!(count_lines(b""), 0);
        assert_eq!(count_lines(b"a\n"), 1);
        assert_eq!(count_lines(b"a\nb"), 2);
        assert_eq!(count_lines(b"a\r\nb\r\n"), 2);
    }

    #[test]
    fn blobs_come_back_in_request_order_and_a_missing_path_is_none() {
        let work = crate::drift::corpus::tests::scratch("git-blobs-work");
        git_in(&work, &["init", "-q", "-b", "main"]);
        fs::write(work.join("a.txt"), "one\ntwo\n").unwrap();
        fs::write(work.join("b.txt"), "x").unwrap();
        commit_all(&work, "first");
        let clone = crate::drift::corpus::tests::scratch("git-blobs-clone").join("r.git");
        bare_clone(&work, &clone);
        let paths = vec![
            "b.txt".to_string(),
            "nope.txt".to_string(),
            "a.txt".to_string(),
        ];
        let blobs = read_blobs(&clone, "HEAD", &paths).unwrap();
        assert_eq!(
            blobs,
            vec![Some(b"x".to_vec()), None, Some(b"one\ntwo\n".to_vec())]
        );
    }
}
