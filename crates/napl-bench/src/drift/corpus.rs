use crate::drift::anchor::{anchor_of, line_number, text, Anchor};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::Path;

#[derive(Clone, Debug)]
pub struct Claim {
    pub id: String,
    pub repo: String,
    pub commit: String,
    pub file: String,
    pub start: usize,
    pub end: usize,
    pub chain: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Commit {
    pub repo: String,
    pub parent: String,
    pub commit: String,
    pub categories: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct Chain {
    pub id: String,
    pub repo: String,
    pub commits: Vec<String>,
    pub claims: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Commit,
    Chain,
}

#[derive(Clone, Debug)]
pub struct Case {
    pub id: String,
    pub kind: Kind,
    pub repo: String,
    pub base: String,
    pub head: String,
    pub via: Vec<String>,
    pub claims: Vec<Claim>,
    pub format_only: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Counts {
    pub commits: u64,
    pub format_commits: u64,
    pub single_claims: u64,
    pub chain_claims: u64,
    pub chains: u64,
    pub format_claims: u64,
}

pub const PINNED: Counts = Counts {
    commits: 500,
    format_commits: 100,
    single_claims: 2500,
    chain_claims: 500,
    chains: 50,
    format_claims: 500,
};

impl Counts {
    pub fn to_json(self) -> Value {
        json!({
            "commits": self.commits,
            "format_commits": self.format_commits,
            "single_claims": self.single_claims,
            "chain_claims": self.chain_claims,
            "chains": self.chains,
            "format_claims": self.format_claims,
        })
    }
}

pub struct Corpus {
    pub commits: Vec<Commit>,
    pub claims: Vec<Claim>,
    pub truth: HashMap<String, Anchor>,
    pub chains: Vec<Chain>,
}

fn rows(dir: &Path, name: &str) -> Result<Vec<Value>, String> {
    let path = dir.join(name);
    let body = fs::read_to_string(&path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    body.lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(index, line)| {
            serde_json::from_str(line)
                .map_err(|error| format!("{} line {}: {error}", path.display(), index + 1))
        })
        .collect()
}

fn strings(row: &Value, key: &str) -> Result<Vec<String>, String> {
    row.get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| format!("missing array field `{key}`"))?
        .iter()
        .map(|item| {
            item.as_str()
                .map(str::to_string)
                .ok_or_else(|| format!("`{key}` holds a non-string"))
        })
        .collect()
}

fn commit_of(row: &Value) -> Result<Commit, String> {
    Ok(Commit {
        repo: text(row, "repo")?,
        parent: text(row, "parent")?,
        commit: text(row, "commit")?,
        categories: strings(row, "categories")?,
    })
}

fn claim_of(row: &Value) -> Result<Claim, String> {
    let chain = match row.get("chain") {
        None | Some(Value::Null) => None,
        Some(_) => Some(text(row, "chain")?),
    };
    Ok(Claim {
        id: text(row, "id")?,
        repo: text(row, "repo")?,
        commit: text(row, "commit")?,
        file: text(row, "file")?,
        start: line_number(row, "start")?,
        end: line_number(row, "end")?,
        chain,
    })
}

fn chain_of(row: &Value) -> Result<Chain, String> {
    Ok(Chain {
        id: text(row, "id")?,
        repo: text(row, "repo")?,
        commits: strings(row, "commits")?,
        claims: strings(row, "claims")?,
    })
}

fn parsed<T>(
    dir: &Path,
    name: &str,
    parse: fn(&Value) -> Result<T, String>,
) -> Result<Vec<T>, String> {
    rows(dir, name)?
        .iter()
        .enumerate()
        .map(|(index, row)| {
            parse(row).map_err(|error| format!("{name} row {}: {error}", index + 1))
        })
        .collect()
}

fn truth_of(dir: &Path) -> Result<HashMap<String, Anchor>, String> {
    let mut truth = HashMap::new();
    for (index, row) in rows(dir, "truth.jsonl")?.iter().enumerate() {
        let claim = text(row, "claim")
            .map_err(|error| format!("truth.jsonl row {}: {error}", index + 1))?;
        let anchor =
            anchor_of(row).map_err(|error| format!("truth.jsonl row {}: {error}", index + 1))?;
        if truth.insert(claim.clone(), anchor).is_some() {
            return Err(format!("truth.jsonl holds claim {claim} twice"));
        }
    }
    Ok(truth)
}

pub fn load(dir: &Path) -> Result<Corpus, String> {
    let corpus = Corpus {
        commits: parsed(dir, "commits.jsonl", commit_of)?,
        claims: parsed(dir, "claims.jsonl", claim_of)?,
        truth: truth_of(dir)?,
        chains: parsed(dir, "chains.jsonl", chain_of)?,
    };
    corpus.check()?;
    Ok(corpus)
}

impl Corpus {
    fn check(&self) -> Result<(), String> {
        let commits: BTreeSet<(&str, &str)> = self
            .commits
            .iter()
            .map(|commit| (commit.repo.as_str(), commit.commit.as_str()))
            .collect();
        let chains: BTreeSet<&str> = self.chains.iter().map(|chain| chain.id.as_str()).collect();
        for claim in &self.claims {
            if !self.truth.contains_key(&claim.id) {
                return Err(format!("claim {} has no row in truth.jsonl", claim.id));
            }
            match &claim.chain {
                None if !commits.contains(&(claim.repo.as_str(), claim.commit.as_str())) => {
                    return Err(format!(
                        "claim {} names a commit that is not in commits.jsonl",
                        claim.id
                    ));
                }
                Some(chain) if !chains.contains(chain.as_str()) => {
                    return Err(format!(
                        "claim {} names the unknown chain {chain}",
                        claim.id
                    ));
                }
                _ => {}
            }
        }
        for claim in &self.claims {
            if let Some(id) = &claim.chain {
                let listed = self
                    .chains
                    .iter()
                    .any(|chain| chain.id == *id && chain.claims.contains(&claim.id));
                if !listed {
                    return Err(format!("claim {} is not listed by chain {id}", claim.id));
                }
            }
        }
        if self.truth.len() != self.claims.len() {
            return Err("truth.jsonl holds a row for a claim that claims.jsonl lacks".to_string());
        }
        Ok(())
    }

    pub fn repos(&self) -> BTreeSet<String> {
        let from_commits = self.commits.iter().map(|commit| commit.repo.clone());
        let from_chains = self.chains.iter().map(|chain| chain.repo.clone());
        from_commits.chain(from_chains).collect()
    }

    fn format_commit_keys(&self) -> BTreeSet<(&str, &str)> {
        self.commits
            .iter()
            .filter(|commit| commit.categories == ["format"])
            .map(|commit| (commit.repo.as_str(), commit.commit.as_str()))
            .collect()
    }

    pub fn counts(&self) -> Counts {
        let format_commits = self.format_commit_keys();
        let single: Vec<&Claim> = self
            .claims
            .iter()
            .filter(|claim| claim.chain.is_none())
            .collect();
        let format_claims = single
            .iter()
            .filter(|claim| format_commits.contains(&(claim.repo.as_str(), claim.commit.as_str())))
            .count();
        Counts {
            commits: self.commits.len() as u64,
            format_commits: format_commits.len() as u64,
            single_claims: single.len() as u64,
            chain_claims: (self.claims.len() - single.len()) as u64,
            chains: self.chains.len() as u64,
            format_claims: format_claims as u64,
        }
    }

    pub fn cases(&self) -> Result<Vec<Case>, String> {
        let mut cases = self.commit_cases()?;
        cases.extend(self.chain_cases()?);
        Ok(cases)
    }

    fn commit_cases(&self) -> Result<Vec<Case>, String> {
        let parents: HashMap<(&str, &str), &str> = self
            .commits
            .iter()
            .map(|commit| {
                (
                    (commit.repo.as_str(), commit.commit.as_str()),
                    commit.parent.as_str(),
                )
            })
            .collect();
        let format_commits = self.format_commit_keys();
        let mut order: Vec<(String, String)> = Vec::new();
        let mut grouped: HashMap<(String, String), Vec<Claim>> = HashMap::new();
        for claim in self.claims.iter().filter(|claim| claim.chain.is_none()) {
            let key = (claim.repo.clone(), claim.commit.clone());
            if !grouped.contains_key(&key) {
                order.push(key.clone());
            }
            grouped.entry(key).or_default().push(claim.clone());
        }
        order
            .into_iter()
            .map(|key| {
                let parent = parents
                    .get(&(key.0.as_str(), key.1.as_str()))
                    .ok_or_else(|| format!("commit {} is not in commits.jsonl", key.1))?;
                let short: String = key.1.chars().take(12).collect();
                Ok(Case {
                    id: format!("{}-{short}", key.0),
                    kind: Kind::Commit,
                    format_only: format_commits.contains(&(key.0.as_str(), key.1.as_str())),
                    base: parent.to_string(),
                    head: key.1.clone(),
                    via: vec![key.1.clone()],
                    claims: grouped.remove(&key).unwrap_or_default(),
                    repo: key.0,
                })
            })
            .collect()
    }

    fn chain_cases(&self) -> Result<Vec<Case>, String> {
        let by_id: HashMap<&str, &Claim> = self
            .claims
            .iter()
            .map(|claim| (claim.id.as_str(), claim))
            .collect();
        self.chains
            .iter()
            .map(|chain| {
                let first = chain
                    .commits
                    .first()
                    .ok_or_else(|| format!("chain {} has no commits", chain.id))?;
                let last = chain.commits.last().unwrap_or(first);
                let claims = chain
                    .claims
                    .iter()
                    .map(|id| {
                        by_id
                            .get(id.as_str())
                            .map(|claim| (*claim).clone())
                            .ok_or_else(|| {
                                format!("chain {} names the unknown claim {id}", chain.id)
                            })
                    })
                    .collect::<Result<Vec<Claim>, String>>()?;
                Ok(Case {
                    id: chain.id.clone(),
                    kind: Kind::Chain,
                    repo: chain.repo.clone(),
                    base: format!("{first}^"),
                    head: last.clone(),
                    via: chain.commits.clone(),
                    claims,
                    format_only: false,
                })
            })
            .collect()
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn scratch(name: &str) -> std::path::PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/rigs/drift-tests")
            .join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    pub fn write_corpus(
        dir: &Path,
        commits: &[Value],
        claims: &[Value],
        truth: &[Value],
        chains: &[Value],
    ) {
        for (name, body) in [
            ("commits.jsonl", commits),
            ("claims.jsonl", claims),
            ("truth.jsonl", truth),
            ("chains.jsonl", chains),
        ] {
            let text: String = body.iter().map(|row| format!("{row}\n")).collect();
            fs::write(dir.join(name), text).unwrap();
        }
    }

    pub fn four_claim_corpus(dir: &Path) {
        let commits = [
            json!({"repo": "r", "parent": "p1", "commit": "c1", "categories": ["rename"]}),
            json!({"repo": "r", "parent": "p2", "commit": "c2", "categories": ["format"]}),
        ];
        let claims = [
            json!({"id": "a", "repo": "r", "commit": "c1", "file": "x.rs", "start": 1, "end": 2, "chain": null}),
            json!({"id": "b", "repo": "r", "commit": "c1", "file": "x.rs", "start": 5, "end": 6, "chain": null}),
            json!({"id": "c", "repo": "r", "commit": "c2", "file": "y.rs", "start": 1, "end": 1, "chain": null}),
            json!({"id": "d", "repo": "r", "commit": "c2", "file": "y.rs", "start": 3, "end": 4, "chain": null}),
        ];
        let truth = [
            json!({"claim": "a", "file": "x.rs", "start": 2, "end": 3}),
            json!({"claim": "b", "deleted": true}),
            json!({"claim": "c", "file": "y.rs", "start": 1, "end": 1}),
            json!({"claim": "d", "file": "y.rs", "start": 3, "end": 4}),
        ];
        write_corpus(dir, &commits, &claims, &truth, &[]);
    }

    #[test]
    fn the_four_claim_corpus_loads_and_counts() {
        let dir = scratch("corpus-four");
        four_claim_corpus(&dir);
        let corpus = load(&dir).unwrap();
        assert_eq!(
            corpus.counts(),
            Counts {
                commits: 2,
                format_commits: 1,
                single_claims: 4,
                chain_claims: 0,
                chains: 0,
                format_claims: 2
            }
        );
        let cases = corpus.cases().unwrap();
        assert_eq!(cases.len(), 2);
        assert_eq!(cases[0].base, "p1");
        assert_eq!(cases[0].head, "c1");
        assert!(!cases[0].format_only);
        assert!(cases[1].format_only);
        assert_eq!(cases[1].claims.len(), 2);
    }

    #[test]
    fn a_claim_without_truth_is_refused() {
        let dir = scratch("corpus-no-truth");
        four_claim_corpus(&dir);
        let kept: String = fs::read_to_string(dir.join("truth.jsonl"))
            .unwrap()
            .lines()
            .take(3)
            .map(|line| format!("{line}\n"))
            .collect();
        fs::write(dir.join("truth.jsonl"), kept).unwrap();
        let error = load(&dir).err().unwrap();
        assert!(error.contains("has no row in truth.jsonl"), "{error}");
    }

    #[test]
    fn a_claim_on_an_unknown_commit_is_refused() {
        let dir = scratch("corpus-unknown-commit");
        four_claim_corpus(&dir);
        let body = fs::read_to_string(dir.join("claims.jsonl"))
            .unwrap()
            .replace("\"c2\"", "\"zz\"");
        fs::write(dir.join("claims.jsonl"), body).unwrap();
        let error = load(&dir).err().unwrap();
        assert!(error.contains("not in commits.jsonl"), "{error}");
    }

    #[test]
    fn a_chain_claim_that_its_chain_does_not_list_is_refused() {
        let dir = scratch("corpus-unlisted-chain-claim");
        let commits =
            [json!({"repo": "r", "parent": "p0", "commit": "k1", "categories": ["unrelated"]})];
        let claims = [
            json!({"id": "ch-01", "repo": "r", "commit": "k1", "file": "x.rs", "start": 1, "end": 2, "chain": "ch"}),
            json!({"id": "ch-02", "repo": "r", "commit": "k1", "file": "x.rs", "start": 3, "end": 4, "chain": "ch"}),
        ];
        let truth = [
            json!({"claim": "ch-01", "deleted": true}),
            json!({"claim": "ch-02", "deleted": true}),
        ];
        let chains = [json!({"id": "ch", "repo": "r", "commits": ["k1"], "claims": ["ch-01"]})];
        write_corpus(&dir, &commits, &claims, &truth, &chains);
        let error = load(&dir).err().unwrap();
        assert!(error.contains("is not listed by chain"), "{error}");
    }

    #[test]
    fn a_missing_file_names_itself() {
        let dir = scratch("corpus-missing");
        let error = load(&dir).err().unwrap();
        assert!(error.contains("commits.jsonl"), "{error}");
    }

    #[test]
    fn a_chain_case_runs_from_the_parent_of_its_first_commit_to_its_last() {
        let dir = scratch("corpus-chain");
        let commits =
            [json!({"repo": "r", "parent": "p0", "commit": "k1", "categories": ["unrelated"]})];
        let claims = [
            json!({"id": "ch-01", "repo": "r", "commit": "k1", "file": "x.rs", "start": 1, "end": 2, "chain": "ch"}),
            json!({"id": "s-1", "repo": "r", "commit": "k1", "file": "x.rs", "start": 4, "end": 4, "chain": null}),
        ];
        let truth = [
            json!({"claim": "ch-01", "deleted": true}),
            json!({"claim": "s-1", "file": "x.rs", "start": 4, "end": 4}),
        ];
        let chains =
            [json!({"id": "ch", "repo": "r", "commits": ["k1", "k2", "k3"], "claims": ["ch-01"]})];
        write_corpus(&dir, &commits, &claims, &truth, &chains);
        let corpus = load(&dir).unwrap();
        let cases = corpus.cases().unwrap();
        assert_eq!(cases.len(), 2);
        let chain = cases.iter().find(|case| case.kind == Kind::Chain).unwrap();
        assert_eq!(chain.base, "k1^");
        assert_eq!(chain.head, "k3");
        assert_eq!(chain.via, ["k1", "k2", "k3"]);
        assert_eq!(corpus.counts().chain_claims, 1);
        assert_eq!(corpus.counts().single_claims, 1);
    }
}
