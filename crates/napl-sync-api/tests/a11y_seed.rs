#![cfg(feature = "it")]

mod common;

use common::machine::Machine;
use common::service::*;
use napl_sync::auth::login;
use napl_sync::config::config_dir;
use napl_sync::credentials::file_store;
use napl_sync::http::new_http;
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

const PROJECT: &str = "p-a";

fn greeting(said: &str) -> String {
    format!(
        "---\nmodule: base\ndeps: []\ntargets: [rust]\n---\n\
         :::docs\n# For people\nThe greeting module, as `greet` shows it.\n\n- One item.\n:::\n\n\
         ## Greeting\n{said}\n\n\
         - Greet by `name`.\n- Never shout.\n\n\
         1. First step.\n2. Second step.\n\n\
         ```\npub fn greet_with_a_rather_long_name_that_has_to_wrap(name: &str) -> String\n```\n\n\
         ::: test\nname: greets\ngiven: {{ who: world }}\nexpect: {{ ok: true }}\n:::\n\n\
         ### A nested heading\nSay it twice.\n"
    )
}

fn sign_in(base: &str, scratch: &Scratch, root: &Path) -> Machine {
    private_data();
    let home = scratch.0.join("home");
    let vars = BTreeMap::from([
        (
            "XDG_CONFIG_HOME".to_string(),
            home.join("config").display().to_string(),
        ),
        (
            "XDG_DATA_HOME".to_string(),
            std::env::var("XDG_DATA_HOME").expect("the data home"),
        ),
        ("NAPL_SYNC_CREDENTIALS".to_string(), "file".to_string()),
    ]);
    let server = std::env::var("NAPL_SYNC_API_BIN").expect("NAPL_SYNC_API_BIN");
    let http = new_http().expect("http");
    let store = file_store(config_dir(&vars).expect("config dir"));
    login(&http, &store, base, &mut |line| {
        let code = line.rsplit(' ').next().expect("a user code");
        let approved = Command::new(&server)
            .args(["approve", code, "--principal", ALICE])
            .status()
            .expect("the server binary runs");
        assert!(approved.success(), "the sign in was not approved");
    })
    .expect("the device login");
    Machine {
        root: root.to_path_buf(),
        env: napl_sync::app::Env {
            cwd: root.to_path_buf(),
            vars,
            exe: PathBuf::from("/usr/bin/napl-sync"),
        },
    }
}

fn checkout(of: &Machine, root: &Path, branch: &str) -> Machine {
    write(
        &root.join(".git/HEAD"),
        &format!("ref: refs/heads/{branch}\n"),
    );
    let machine = Machine {
        root: root.to_path_buf(),
        env: napl_sync::app::Env {
            cwd: root.to_path_buf(),
            vars: of.env.vars.clone(),
            exe: of.env.exe.clone(),
        },
    };
    machine.sync(&["link", "--project", PROJECT], 0);
    machine
}

fn amend(workspace: &Path, scratch: &Path, said: &str) {
    write(&workspace.join(PROMPT), &greeting(said));
    land(
        workspace,
        scratch,
        "base",
        &format!("pub fn greet() -> u32 {{ {} }}\n", said.len()),
    );
}

fn deviates(workspace: &Path, said: &str) {
    let judged = napl::verdicts::sentences(workspace, None).expect("sentences");
    let found = judged
        .iter()
        .find(|judged| judged.text == said)
        .unwrap_or_else(|| panic!("no sentence reads {said:?}: {judged:?}"));
    let fresh = napl::verdicts::Fresh {
        sentence: found.sentence.clone(),
        verdict: "code-deviates".to_string(),
        spec_hash: found.spec_hash.clone(),
        code_fingerprint: found.fingerprint(),
        evidence: "evidence".to_string(),
    };
    napl::verdicts::record(
        workspace,
        &napl_store::hash::content_hash("bundle-1"),
        &json!({"harness": "claude-code", "model": "judge-model"}),
        &[fresh],
    )
    .expect("a verdict");
}

#[test]
#[ignore = "run by packages/web test:a11y against a server it starts"]
fn seed_the_pages() {
    let base = std::env::var("NAPL_A11Y_BASE").expect("NAPL_A11Y_BASE");
    let scratch = Scratch::new("a11y");
    let workspace = scratch.0.join("ws");
    std::fs::create_dir_all(workspace.join(".napl")).expect("ws");
    write(&workspace.join(".git/HEAD"), "ref: refs/heads/main\n");
    write_prompt(&workspace, "base", &[], "## Greeting\nSay hello.");
    amend(&workspace, &scratch.0, "Say hello. Wave goodbye.");
    write_prompt(&workspace, "extra", &["base"], "## Farewell\nBow out.");
    land(
        &workspace,
        &scratch.0,
        "extra",
        "pub fn bow() -> u8 { 1 }\n",
    );

    let main = sign_in(&base, &scratch, &workspace);
    main.sync(&["link", "--project", PROJECT], 0);
    main.sync(&["push"], 0);

    let copy = scratch.0.join("feature");
    copy_tree(&workspace, &copy);
    let feature = checkout(&main, &copy, "feature");
    amend(
        &copy,
        &scratch.0,
        "Say hi. Wave goodbye. Smile at everyone.",
    );
    feature.sync(&["push"], 0);

    amend(&workspace, &scratch.0, "Say howdy. Wave goodbye.");
    main.sync(&["push"], 0);
    deviates(&workspace, "Say howdy.");
    approve_text(
        &workspace,
        "p-warm",
        "base",
        &greeting("Say warm words. Wave goodbye."),
        ALICE,
    );
    main.sync(&["push"], 0);
}
