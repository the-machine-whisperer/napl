use std::collections::BTreeSet;

use crate::drift::unquote;
use crate::review::POLICY_FILE;

const PROPOSAL_DIR: &str = ".napl/store/proposals/";

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Touched {
    pub policy: bool,
    pub proposals: BTreeSet<String>,
    pub paths: BTreeSet<String>,
}

fn named_path(header: &str) -> Option<String> {
    if header.ends_with('"') {
        let (_, quoted) = header.rsplit_once(" \"b/")?;
        return unquote(quoted.strip_suffix('"')?);
    }
    let length = header.len().checked_sub(5)?;
    let path = header.get(2..2 + length / 2)?;
    (header.starts_with("a/") && header[2 + path.len()..] == format!(" b/{path}"))
        .then(|| path.to_string())
}

fn renamed_path(line: &str) -> Option<String> {
    let to = line
        .strip_prefix("rename to ")
        .or_else(|| line.strip_prefix("copy to "))?;
    match to.strip_prefix('"') {
        Some(quoted) => unquote(quoted.strip_suffix('"')?),
        None => Some(to.to_string()),
    }
}

pub fn touched(diff: &str, prefix: &str) -> Touched {
    let policy = format!("{prefix}{POLICY_FILE}");
    let proposals = format!("{prefix}{PROPOSAL_DIR}");
    let mut found = Touched::default();
    for path in diff.lines().filter_map(|line| {
        line.strip_prefix("diff --git ")
            .and_then(named_path)
            .or_else(|| renamed_path(line))
    }) {
        if path == policy {
            found.policy = true;
        }
        if let Some(id) = path.strip_prefix(&proposals) {
            found.proposals.insert(id.to_string());
        }
        if let Some(inside) = path.strip_prefix(prefix) {
            found.paths.insert(inside.to_string());
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers_name_their_paths_with_spaces_and_quoting() {
        let diff = "diff --git a/pkg a/.napl/policy.json b/pkg a/.napl/policy.json\n+diff --git a/x b/x\ndiff --git \"a/pkg a/.napl/store/proposals/p-\\303\\251\" \"b/pkg a/.napl/store/proposals/p-\\303\\251\"\n";
        let found = touched(diff, "pkg a/");
        assert!(found.policy);
        assert_eq!(found.proposals.iter().collect::<Vec<_>>(), ["p-\u{e9}"]);
        let renamed =
            "diff --git a/app/x.py b/lib/x.py\nrename from app/x.py\nrename to lib/x.py\n";
        assert_eq!(
            touched(renamed, "").paths.iter().collect::<Vec<_>>(),
            ["lib/x.py"]
        );
        assert!(!touched("diff --git a/README.md b/README.md\n", "").policy);
    }
}
