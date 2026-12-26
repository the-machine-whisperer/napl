mod common;

use std::path::{Path, PathBuf};

use common::{napl, scratch, write, Scratch};
use serde_json::{json, Value};

const ANCHORED: &str = "---\nmodule: shop\nkind: anchored\ncovers: [\"src/**\"]\n---\n# Shop\n\n## Alpha\n\nAlpha stays.\n\n## Beta\n\nBeta stays.\n";

fn run(ws: &Path, args: &[&str]) -> (i32, Value) {
    let result = napl(ws, args);
    let value = serde_json::from_slice(&result.stdout)
        .unwrap_or_else(|err| panic!("{args:?} printed no JSON: {err}"));
    (result.exit_code, value)
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_tree(&entry.path(), &target);
        } else if !target.exists() {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

fn claimed(ws: &Path, text: &str, sentence: &str, path: &str) {
    let line = text
        .lines()
        .position(|line| line.contains(sentence))
        .unwrap()
        + 1;
    let claim = json!({"sentence": {"promptLines": [line, line]}, "path": path, "lines": [1, 1]});
    napl::kinds::land(ws, "shop", text, &[claim]).unwrap();
}

struct Sides {
    _scratch: Scratch,
    ours: PathBuf,
    theirs: PathBuf,
}

fn anchored(label: &str) -> Sides {
    let scratch = scratch(label);
    let ours = scratch.root.join("ours");
    std::fs::create_dir_all(&ours).unwrap();
    assert_eq!(napl(&ours, &["init"]).exit_code, 0);
    write(&ours.join("src/alpha.py"), "alpha = 1\n");
    write(&ours.join("src/beta.py"), "beta = 1\n");
    write(&ours.join("shop/shop.napl"), ANCHORED);
    napl::kinds::land(&ours, "shop", ANCHORED, &[]).unwrap();
    let theirs = scratch.root.join("theirs");
    copy_tree(&ours, &theirs);
    Sides {
        _scratch: scratch,
        ours,
        theirs,
    }
}

fn fetched(sides: &Sides) -> String {
    let objects = Path::new(".napl/store/objects");
    copy_tree(&sides.theirs.join(objects), &sides.ours.join(objects));
    common::head(&sides.theirs).unwrap()
}

fn blamed(ws: &Path, path: &str) -> Vec<String> {
    let (code, out) = run(ws, &["blame", path]);
    assert_eq!(code, 0, "{out}");
    out["claims"]
        .as_array()
        .unwrap()
        .iter()
        .map(|claim| claim["text"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn two_landings_of_one_anchored_module_join_claim_by_claim() {
    let sides = anchored("join");
    let ws = sides.ours.clone();
    let mine = ANCHORED.replace("Alpha stays.\n", "Alpha stays.\n\nAlpha grows.\n");
    write(&ws.join("src/alpha.py"), "alpha = 2\n");
    claimed(&ws, &mine, "Alpha grows.", "src/alpha.py");
    let yours = ANCHORED.replace("Beta stays.\n", "Beta stays.\n\nBeta grows.\n");
    write(&sides.theirs.join("src/beta.py"), "beta = 2\n");
    claimed(&sides.theirs, &yours, "Beta grows.", "src/beta.py");
    let theirs = fetched(&sides);
    let ours = common::head(&ws).unwrap();
    let (code, one) = run(&ws, &["merge", &ours, &theirs]);
    assert_eq!(code, 0, "{one}");
    let (code, other) = run(&ws, &["merge", &theirs, &ours]);
    assert_eq!(code, 0, "{other}");
    assert_eq!(
        one["head"], other["head"],
        "the join does not depend on the side order"
    );
    let (code, predicted) = run(&ws, &["merge", "--predict", &ours, &theirs]);
    assert_eq!(code, 0, "{predicted}");
    assert_eq!(predicted["conflicts"], json!([]), "{predicted}");

    let (code, out) = run(&ws, &["merge", "--repair-head", "--theirs", &theirs]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["result"], "merged");
    let merged = mine.replace("Beta stays.\n", "Beta stays.\n\nBeta grows.\n");
    write(&ws.join("shop/shop.napl"), &merged);
    write(&ws.join("src/beta.py"), "beta = 2\n");
    assert_eq!(blamed(&ws, "src/alpha.py"), ["Alpha grows."]);
    assert_eq!(blamed(&ws, "src/beta.py"), ["Beta grows."]);
    let (code, status) = run(&ws, &["status"]);
    assert_eq!(code, 0, "{status}");
    assert_eq!(status["pending"], json!([]), "{status}");
    let (code, fsck) = run(&ws, &["fsck"]);
    assert_eq!(code, 0, "{fsck}");
}

#[test]
fn two_landings_that_changed_one_covered_file_stay_a_conflict_that_says_why() {
    let sides = anchored("join-refused");
    let ws = sides.ours.clone();
    let mine = ANCHORED.replace("Alpha stays.\n", "Alpha stays.\n\nAlpha grows.\n");
    write(&ws.join("src/alpha.py"), "alpha = 2\n");
    claimed(&ws, &mine, "Alpha grows.", "src/alpha.py");
    let yours = ANCHORED.replace("Beta stays.\n", "Beta stays.\n\nBeta grows.\n");
    write(&sides.theirs.join("src/alpha.py"), "alpha = 3\n");
    claimed(&sides.theirs, &yours, "Beta grows.", "src/alpha.py");
    let theirs = fetched(&sides);

    let before = common::head(&ws);
    let (code, out) = run(&ws, &["merge", "--repair-head", "--theirs", &theirs]);
    assert_eq!(code, 30, "{out}");
    let detail = out["conflicts"][0]["detail"].as_str().unwrap();
    assert!(detail.contains("covered file src/alpha.py"), "{out}");
    assert_eq!(common::head(&ws), before);
}

#[test]
fn two_landings_of_one_spec_module_join_their_sentences() {
    let scratch = scratch("join-spec");
    let ws = scratch.root.join("ours");
    std::fs::create_dir_all(&ws).unwrap();
    assert_eq!(napl(&ws, &["init"]).exit_code, 0);
    let base = "---\nmodule: words\nkind: spec\n---\n# Words\n\n## One\n\nOne stays.\n\n## Two\n\nTwo stays.\n";
    write(&ws.join("words.napl"), base);
    napl::kinds::land(&ws, "words", base, &[]).unwrap();
    let theirs_ws = scratch.root.join("theirs");
    copy_tree(&ws, &theirs_ws);
    let mine = base.replace("One stays.\n", "One stays.\n\nOne grows.\n");
    napl::kinds::land(&ws, "words", &mine, &[]).unwrap();
    let yours = base.replace("Two stays.\n", "Two stays.\n\nTwo grows.\n");
    napl::kinds::land(&theirs_ws, "words", &yours, &[]).unwrap();
    let sides = Sides {
        _scratch: scratch,
        ours: ws.clone(),
        theirs: theirs_ws,
    };
    let theirs = fetched(&sides);

    let (code, out) = run(&ws, &["merge", "--repair-head", "--theirs", &theirs]);
    assert_eq!(code, 0, "{out}");
    write(
        &ws.join("words.napl"),
        &mine.replace("Two stays.\n", "Two stays.\n\nTwo grows.\n"),
    );
    let (code, status) = run(&ws, &["status"]);
    assert_eq!(code, 0, "{status}");
    assert_eq!(status["pending"], json!([]), "{status}");
    let (code, fsck) = run(&ws, &["fsck"]);
    assert_eq!(code, 0, "{fsck}");
}
