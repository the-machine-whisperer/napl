use super::service::{operator, private_data, write, Scratch, Service};
use napl_sync::app::{run, Env};
use napl_sync::auth::login;
use napl_sync::config::{config_dir, data_dir};
use napl_sync::credentials::file_store;
use napl_sync::filter::for_invocation;
use napl_sync::http::new_http;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub struct Machine {
    pub root: PathBuf,
    pub env: Env,
}

impl Machine {
    /// A signed-in checkout. Its private data lives where the approvals of this
    /// process are recorded, one directory per checkout.
    pub fn new(service: &Service, scratch: &Scratch, root: &Path, principal: &str) -> Machine {
        private_data();
        let home = scratch.0.join(principal);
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
        std::fs::create_dir_all(root.join(".git")).expect("git");
        std::fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").expect("HEAD");
        let http = new_http().expect("http");
        let store = file_store(config_dir(&vars).expect("config dir"));
        let signed_in = login(&http, &store, &service.base, &mut |line| {
            let code = line.rsplit(' ').next().expect("a user code");
            let (ok, said) = operator(&service.infra, &["approve", code, "--principal", principal]);
            assert!(ok, "{said}");
        })
        .expect("the device login");
        assert_eq!(signed_in.credential.principal, principal);
        let machine = Machine {
            root: root.to_path_buf(),
            env: Env {
                cwd: root.to_path_buf(),
                vars,
                exe: PathBuf::from("/usr/bin/napl-sync"),
            },
        };
        machine.sync(&["link", "--project", "p-a"], 0);
        machine
    }

    #[track_caller]
    pub fn sync(&self, args: &[&str], exit: i32) -> Value {
        let argv: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
        let filter = for_invocation(&argv, &self.root);
        let reply = run(&argv, &self.env, Some(&*filter));
        assert_eq!(reply.exit_code, exit, "{args:?}: {}", reply.body);
        reply.body
    }

    pub fn decided_here(&self, decision: &str) {
        let data = data_dir(&self.env.vars, &self.root).expect("data dir");
        write(&data.join(format!("decisions/{decision}.json")), "{}");
    }
}
