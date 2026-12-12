use super::fsx::{chain_digest, tree_digest, Tree};
use super::generate;
use super::model::{self, Kind, ModuleModel};
use super::rng::Rng;

const AMENDMENT_STREAM: u64 = u64::MAX;

pub struct Amendment {
    pub step: usize,
    pub module: String,
    pub kind: Kind,
    pub files: Tree,
}

pub struct Script {
    models: Vec<ModuleModel>,
    rng: Rng,
    step: usize,
    total: usize,
    digest: String,
    workspace: Tree,
}

impl Script {
    pub fn new(modules: usize, covered_lines: usize, total: usize, seed: u64) -> (Script, Tree) {
        let models = generate::initial_models(modules, covered_lines, seed);
        let initial = generate::initial_tree(&models);
        let workspace: Tree = initial
            .iter()
            .filter(|(path, _)| path.starts_with("ws/"))
            .map(|(path, bytes)| (path.clone(), bytes.clone()))
            .collect();
        let script = Script {
            models,
            rng: Rng::stream(seed, AMENDMENT_STREAM),
            step: 0,
            total,
            digest: String::new(),
            workspace,
        };
        (script, initial)
    }

    pub fn module_names(&self) -> Vec<String> {
        self.models.iter().map(|model| model.name.clone()).collect()
    }

    pub fn covered_lines(&self) -> usize {
        self.models.iter().map(ModuleModel::covered_lines).sum()
    }

    pub fn section_counts(&self) -> (usize, usize) {
        let counts = self.models.iter().map(|model| model.sections.len());
        (counts.clone().min().unwrap_or(0), counts.max().unwrap_or(0))
    }

    pub fn advance(&mut self) -> Option<Amendment> {
        if self.step >= self.total {
            return None;
        }
        self.step += 1;
        let which = self.rng.below(self.models.len());
        let kind = model::choose_kind(&mut self.rng);
        model::amend(&mut self.models[which], kind, &mut self.rng);
        let files = generate::amendment_tree(&self.models[which], self.step, kind);
        let name = self.models[which].name.clone();
        let entry = format!(
            "{}:{name}:{}:{}",
            self.step,
            kind.label(),
            tree_digest(&files)
        );
        self.digest = chain_digest(&self.digest, &entry);
        for (path, bytes) in &files {
            if path.starts_with("ws/") {
                self.workspace.insert(path.clone(), bytes.clone());
            }
        }
        Some(Amendment {
            step: self.step,
            module: name,
            kind,
            files,
        })
    }

    pub fn amendments_digest(&self) -> String {
        self.digest.clone()
    }

    pub fn workspace_digest(&self) -> String {
        tree_digest(&self.workspace)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drain(script: &mut Script) -> Vec<(usize, String, Kind)> {
        let mut seen = Vec::new();
        while let Some(amendment) = script.advance() {
            seen.push((amendment.step, amendment.module, amendment.kind));
        }
        seen
    }

    #[test]
    fn the_same_seed_replays_the_same_amendments_and_the_same_final_tree() {
        let (mut left, initial_left) = Script::new(7, 1750, 120, 11);
        let (mut right, initial_right) = Script::new(7, 1750, 120, 11);
        assert_eq!(tree_digest(&initial_left), tree_digest(&initial_right));
        assert_eq!(drain(&mut left), drain(&mut right));
        assert_eq!(left.amendments_digest(), right.amendments_digest());
        assert_eq!(left.workspace_digest(), right.workspace_digest());
    }

    #[test]
    fn another_seed_changes_the_amendments_and_the_final_tree() {
        let (mut left, _) = Script::new(7, 1750, 60, 11);
        let (mut right, _) = Script::new(7, 1750, 60, 12);
        drain(&mut left);
        drain(&mut right);
        assert_ne!(left.amendments_digest(), right.amendments_digest());
        assert_ne!(left.workspace_digest(), right.workspace_digest());
    }

    #[test]
    fn the_script_ends_after_exactly_the_requested_number_of_amendments() {
        let (mut script, _) = Script::new(3, 450, 25, 2);
        let seen = drain(&mut script);
        assert_eq!(seen.len(), 25);
        assert_eq!(seen.first().map(|entry| entry.0), Some(1));
        assert_eq!(seen.last().map(|entry| entry.0), Some(25));
        assert!(script.advance().is_none());
    }

    #[test]
    fn the_final_tree_differs_from_the_initial_one_and_the_digest_chain_moves_every_step() {
        let (mut script, initial) = Script::new(3, 450, 10, 2);
        let initial_workspace: Tree = initial
            .iter()
            .filter(|(path, _)| path.starts_with("ws/"))
            .map(|(path, bytes)| (path.clone(), bytes.clone()))
            .collect();
        let before = script.workspace_digest();
        assert_eq!(before, tree_digest(&initial_workspace));
        let mut digests = vec![script.amendments_digest()];
        while script.advance().is_some() {
            digests.push(script.amendments_digest());
        }
        digests.sort();
        digests.dedup();
        assert_eq!(digests.len(), 11);
        assert_ne!(before, script.workspace_digest());
    }

    #[test]
    fn the_script_reports_module_names_covered_lines_and_section_bounds() {
        let (script, _) = Script::new(5, 1250, 1, 3);
        assert_eq!(
            script.module_names(),
            vec!["m000", "m001", "m002", "m003", "m004"]
        );
        assert_eq!(script.covered_lines(), 1250);
        let (fewest, most) = script.section_counts();
        assert!(fewest >= 3 && most <= 8);
    }

    #[test]
    fn every_amendment_file_set_names_a_code_file_of_the_module_it_amends() {
        let (mut script, _) = Script::new(4, 800, 40, 9);
        while let Some(amendment) = script.advance() {
            let code = format!("ws/{0}/src/{0}.rs", amendment.module);
            assert!(amendment.files.contains_key(&code));
            assert_eq!(
                amendment
                    .files
                    .contains_key(&generate::map_path(amendment.step)),
                amendment.kind.needs_affirmation()
            );
        }
    }
}
