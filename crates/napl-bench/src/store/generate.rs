use super::args::{MAX_LINES, MIN_LINES};
use super::fsx::Tree;
use super::model::{self, Kind, ModuleModel};
use super::rng::Rng;

const IGNORE: &str =
    ".napl/staging/\n.napl/store/tmp/\n.napl/usage-proxy.state\n.napl/usage-proxy.jsonl\n";

pub fn distribute(modules: usize, total: usize, seed: u64) -> Vec<usize> {
    let mut rng = Rng::stream(seed, 0);
    let mut lines = vec![MIN_LINES; modules];
    let mut remaining = total.saturating_sub(modules * MIN_LINES);
    while remaining > 0 {
        let drawn = rng.below(modules);
        let Some(at) = (0..modules)
            .map(|step| (drawn + step) % modules)
            .find(|&candidate| lines[candidate] < MAX_LINES)
        else {
            break;
        };
        let add = rng.between(1, 40).min(MAX_LINES - lines[at]).min(remaining);
        lines[at] += add;
        remaining -= add;
    }
    lines
}

pub fn initial_models(modules: usize, total: usize, seed: u64) -> Vec<ModuleModel> {
    distribute(modules, total, seed)
        .into_iter()
        .enumerate()
        .map(|(index, lines)| model::new_module(index, lines, seed))
        .collect()
}

fn workspace_manifest(models: &[ModuleModel]) -> String {
    let mut text = "[workspace]\nresolver = \"2\"\nmembers = [\n".to_string();
    for model in models {
        text.push_str(&format!("    \"{}\",\n", model.name));
    }
    text.push_str("]\n");
    text
}

pub fn initial_tree(models: &[ModuleModel]) -> Tree {
    let mut tree = Tree::new();
    tree.insert(
        "ws/Cargo.toml".to_string(),
        workspace_manifest(models).into_bytes(),
    );
    tree.insert("ws/.gitignore".to_string(), IGNORE.as_bytes().to_vec());
    for model in models {
        tree.insert(
            format!("ws/{}/Cargo.toml", model.name),
            model.render_manifest().into_bytes(),
        );
        tree.insert(
            format!("ws/{}", model.prompt_path()),
            model.render_prompt().into_bytes(),
        );
        tree.insert(
            format!("ws/{}", model.code_path()),
            model.render_code().into_bytes(),
        );
        tree.insert(
            format!("attr/{}.yaml", model.name),
            model.render_map().into_bytes(),
        );
    }
    tree
}

pub fn map_path(step: usize) -> String {
    format!("attr/t{step:06}.yaml")
}

pub fn amendment_tree(model: &ModuleModel, step: usize, kind: Kind) -> Tree {
    let mut tree = Tree::new();
    tree.insert(
        format!("ws/{}", model.code_path()),
        model.render_code().into_bytes(),
    );
    if matches!(kind, Kind::Rewrite | Kind::Extend) {
        tree.insert(
            format!("ws/{}", model.prompt_path()),
            model.render_prompt().into_bytes(),
        );
    }
    if kind.needs_affirmation() {
        tree.insert(map_path(step), model.render_map().into_bytes());
    }
    tree
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::fsx::tree_digest;

    #[test]
    fn the_distribution_sums_exactly_and_stays_inside_the_per_module_bounds() {
        for (modules, total) in [
            (1, 50),
            (1, 400),
            (7, 1750),
            (7, 350),
            (7, 2800),
            (50, 12_500),
            (200, 50_000),
        ] {
            let lines = distribute(modules, total, 3);
            assert_eq!(lines.len(), modules);
            assert_eq!(lines.iter().sum::<usize>(), total);
            assert!(lines
                .iter()
                .all(|count| (MIN_LINES..=MAX_LINES).contains(count)));
        }
    }

    #[test]
    fn the_distribution_depends_on_the_seed_and_only_on_the_seed() {
        assert_eq!(distribute(30, 7500, 5), distribute(30, 7500, 5));
        assert_ne!(distribute(30, 7500, 5), distribute(30, 7500, 6));
    }

    #[test]
    fn the_reference_workspace_has_two_hundred_modules_and_fifty_thousand_covered_lines() {
        let models = initial_models(200, 50_000, 1);
        assert_eq!(models.len(), 200);
        assert_eq!(
            models.iter().map(ModuleModel::covered_lines).sum::<usize>(),
            50_000
        );
        assert!(models
            .iter()
            .all(|model| (3..=8).contains(&model.sections.len())));
    }

    #[test]
    fn the_same_seed_gives_a_byte_identical_tree_and_another_seed_does_not() {
        let first = tree_digest(&initial_tree(&initial_models(9, 2250, 4)));
        let again = tree_digest(&initial_tree(&initial_models(9, 2250, 4)));
        let other = tree_digest(&initial_tree(&initial_models(9, 2250, 5)));
        assert_eq!(first, again);
        assert_ne!(first, other);
    }

    #[test]
    fn the_initial_tree_holds_one_prompt_one_code_file_one_manifest_and_one_map_per_module() {
        let tree = initial_tree(&initial_models(3, 450, 1));
        let keys: Vec<&str> = tree.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            vec![
                "attr/m000.yaml",
                "attr/m001.yaml",
                "attr/m002.yaml",
                "ws/.gitignore",
                "ws/Cargo.toml",
                "ws/m000/Cargo.toml",
                "ws/m000/m000.napl",
                "ws/m000/src/m000.rs",
                "ws/m001/Cargo.toml",
                "ws/m001/m001.napl",
                "ws/m001/src/m001.rs",
                "ws/m002/Cargo.toml",
                "ws/m002/m002.napl",
                "ws/m002/src/m002.rs",
            ]
        );
        let manifest = String::from_utf8(tree["ws/Cargo.toml"].clone()).unwrap();
        assert!(manifest.contains("\"m002\","));
    }

    #[test]
    fn an_amendment_tree_carries_only_the_files_its_kind_changes() {
        let models = initial_models(1, 100, 1);
        let model = &models[0];
        let names = |tree: &Tree| tree.keys().cloned().collect::<Vec<String>>();
        assert_eq!(
            names(&amendment_tree(model, 7, Kind::Shift)),
            vec!["ws/m000/src/m000.rs"]
        );
        assert_eq!(
            names(&amendment_tree(model, 7, Kind::Patch)),
            vec!["attr/t000007.yaml", "ws/m000/src/m000.rs"]
        );
        assert_eq!(
            names(&amendment_tree(model, 8, Kind::Extend)),
            vec![
                "attr/t000008.yaml",
                "ws/m000/m000.napl",
                "ws/m000/src/m000.rs"
            ]
        );
        assert_eq!(names(&amendment_tree(model, 9, Kind::Rewrite)).len(), 3);
    }
}
