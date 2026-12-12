use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

const EPOCH: u64 = 1_767_225_600;

#[derive(Debug, PartialEq, Eq)]
pub struct Counts {
    pub size_pack_bytes: u64,
    pub size_loose_bytes: u64,
    pub packs: u64,
    pub objects: u64,
}

pub struct Git {
    dir: PathBuf,
}

pub fn parse_counts(text: &str) -> Result<Counts, String> {
    let fields: BTreeMap<&str, u64> = text
        .lines()
        .filter_map(|line| line.split_once(':'))
        .filter_map(|(key, value)| value.trim().parse().ok().map(|parsed| (key.trim(), parsed)))
        .collect();
    let read = |key: &str| {
        fields
            .get(key)
            .copied()
            .ok_or_else(|| format!("git count-objects -v gave no `{key}`"))
    };
    Ok(Counts {
        size_pack_bytes: read("size-pack")? * 1024,
        size_loose_bytes: read("size")? * 1024,
        packs: read("packs")?,
        objects: read("count")? + read("in-pack")?,
    })
}

impl Git {
    fn command(&self, step: u64, args: &[&str]) -> Result<String, String> {
        let stamp = format!("{} +0000", EPOCH + step);
        let output = Command::new("git")
            .args([
                "-c",
                "gc.auto=0",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .current_dir(&self.dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "napl-bench")
            .env("GIT_AUTHOR_EMAIL", "napl-bench@localhost")
            .env("GIT_COMMITTER_NAME", "napl-bench")
            .env("GIT_COMMITTER_EMAIL", "napl-bench@localhost")
            .env("GIT_AUTHOR_DATE", &stamp)
            .env("GIT_COMMITTER_DATE", &stamp)
            .output()
            .map_err(|error| format!("cannot start git: {error}"))?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            let tail: String = String::from_utf8_lossy(&output.stderr)
                .chars()
                .take(300)
                .collect();
            Err(format!("git {} failed: {tail}", args.join(" ")))
        }
    }

    pub fn init(dir: &Path) -> Result<Git, String> {
        let git = Git {
            dir: dir.to_path_buf(),
        };
        git.command(0, &["init", "-q"])?;
        Ok(git)
    }

    pub fn commit_napl(&self, step: u64, label: &str) -> Result<(), String> {
        self.command(step, &["add", "-A", "--", ".napl"])?;
        self.command(step, &["commit", "-q", "--allow-empty", "-m", label])?;
        Ok(())
    }

    pub fn gc_aggressive(&self, step: u64) -> Result<(), String> {
        self.command(step, &["gc", "--aggressive", "--prune=now", "-q"])?;
        Ok(())
    }

    pub fn counts(&self) -> Result<Counts, String> {
        parse_counts(&self.command(0, &["count-objects", "-v"])?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::fsx::rigs_root;
    use std::fs;

    #[test]
    fn counts_come_from_the_count_objects_listing_in_bytes() {
        let text = "count: 3\nsize: 12\nin-pack: 40\npacks: 2\nsize-pack: 100\nprune-packable: 0\ngarbage: 0\nsize-garbage: 0\n";
        assert_eq!(
            parse_counts(text),
            Ok(Counts {
                size_pack_bytes: 102_400,
                size_loose_bytes: 12_288,
                packs: 2,
                objects: 43,
            })
        );
    }

    #[test]
    fn a_listing_without_a_size_pack_is_an_error() {
        assert!(parse_counts("count: 1\nsize: 1\nin-pack: 0\npacks: 0\n").is_err());
    }

    #[test]
    fn a_scratch_repository_commits_only_the_napl_directory_and_packs_it() {
        let dir = rigs_root().join(format!("unit-git-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".napl")).unwrap();
        fs::write(dir.join(".napl").join("HEAD"), "one\n").unwrap();
        fs::write(dir.join("outside.txt"), "not tracked\n").unwrap();
        let git = Git::init(&dir).unwrap();
        git.commit_napl(1, "first").unwrap();
        fs::write(dir.join(".napl").join("HEAD"), "two\n").unwrap();
        git.commit_napl(2, "second").unwrap();
        let tracked = git.command(0, &["ls-files"]).unwrap();
        assert_eq!(tracked.trim(), ".napl/HEAD");
        let before = git.counts().unwrap();
        assert!(before.objects >= 5);
        git.gc_aggressive(3).unwrap();
        let after = git.counts().unwrap();
        assert_eq!(after.packs, 1);
        assert_eq!(after.size_loose_bytes, 0);
        assert!(after.size_pack_bytes > 0);
        fs::remove_dir_all(&dir).unwrap();
    }
}
