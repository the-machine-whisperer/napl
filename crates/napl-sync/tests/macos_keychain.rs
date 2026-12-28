#![cfg(unix)]

mod support;

use napl_sync::app::{run_on, Env, Host};
use napl_sync::outcome::Reply;
use serde_json::Value;
use support::{files_under, filter, to_hex, Fake, Repo, Standin};

struct Mac {
    standin: Standin,
    fake: Fake,
    repo: Repo,
    env: Env,
}

impl Mac {
    fn new() -> Mac {
        let repo = Repo::new();
        let mut env = repo.env();
        env.vars.remove("NAPL_SYNC_CREDENTIALS");
        Mac {
            standin: Standin::new(),
            fake: Fake::start(),
            repo,
            env,
        }
    }

    fn run(&self, args: &[&str]) -> Reply {
        let argv: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
        let host = Host {
            security: Some(self.standin.tool("security")),
        };
        run_on(&host, &argv, &self.env, Some(filter().as_ref()))
    }

    fn log_in(&self) -> Reply {
        self.run(&["login", "--server", &self.fake.url])
    }

    fn tokens(&self) -> [String; 2] {
        let state = self.fake.state();
        [state.access.clone(), state.refresh.clone()]
    }

    fn assert_no_secret_among_the_arguments(&self) {
        let arguments = self.standin.arguments();
        for token in self.tokens() {
            assert!(!arguments.contains(&token), "{arguments}");
            assert!(!arguments.contains(&to_hex(&token)), "{arguments}");
        }
    }
}

fn outcome(reply: &Reply) -> (i32, &str) {
    (
        reply.exit_code,
        reply.body["outcome"].as_str().unwrap_or_default(),
    )
}

#[test]
fn the_macos_keychain_holds_the_tokens_and_security_reads_them_from_standard_input() {
    let mac = Mac::new();
    let login = mac.log_in();
    assert_eq!(login.body["storedIn"], "keychain", "{}", login.body);
    mac.assert_no_secret_among_the_arguments();
    let [access, refresh] = mac.tokens();
    let input = mac.standin.input();
    let account = format!(
        "add-generic-password -U -a \"{}\" -s \"napl-sync:",
        mac.fake.url
    );
    assert!(input.contains(&account), "{input}");
    assert!(input.contains(&to_hex(&access)), "{input}");
    assert_eq!(mac.standin.held().len(), 1);
    assert_eq!(mac.standin.held()[0]["refreshToken"], refresh.as_str());
    assert!(mac.standin.arguments().contains("security\t-i\n"));
    assert!(mac.standin.arguments().contains("find-generic-password"));
    for token in [&access, &refresh] {
        assert!(!files_under(&mac.repo.config).contains(token.as_str()));
        assert!(!login.body.to_string().contains(token.as_str()));
    }

    mac.fake.state().access = "expired".to_string();
    let me = mac.run(&["whoami"]);
    assert_eq!(me.body["principal"], "p-1", "{}", me.body);
    assert_ne!(mac.tokens()[1], refresh);
    assert_eq!(
        mac.standin.held()[0]["refreshToken"],
        mac.tokens()[1].as_str()
    );
    mac.assert_no_secret_among_the_arguments();

    let logout = mac.run(&["logout"]);
    assert_eq!(logout.body["revoked"], true, "{}", logout.body);
    assert_eq!(mac.standin.held(), Vec::<Value>::new());
    assert!(mac.standin.arguments().contains("delete-generic-password"));
}

fn force_the_file(mac: &mut Mac, forced: bool) {
    if forced {
        mac.env
            .vars
            .insert("NAPL_SYNC_CREDENTIALS".to_string(), "file".to_string());
    } else {
        mac.env.vars.remove("NAPL_SYNC_CREDENTIALS");
    }
}

#[test]
fn an_existing_file_login_is_refreshed_in_the_file_where_the_macos_keychain_needs_a_person() {
    let mut mac = Mac::new();
    force_the_file(&mut mac, true);
    assert_eq!(mac.log_in().exit_code, 0);
    force_the_file(&mut mac, false);
    let [_, spent] = mac.tokens();
    mac.standin.mode("locked");
    mac.fake.state().access = "expired".to_string();
    let mark = mac.fake.mark();
    let me = mac.run(&["whoami"]);
    assert_eq!(me.body["principal"], "p-1", "{}", me.body);
    let refreshed = mac
        .fake
        .since(mark)
        .iter()
        .filter(|request| request.path == "/v1/auth/refresh")
        .count();
    assert_eq!(refreshed, 1);
    let file = files_under(&mac.repo.config);
    assert!(file.contains(&mac.tokens()[1]), "{file}");
    assert!(!file.contains(&spent), "{file}");
    assert!(!file.contains("keychain"), "{file}");
    assert_eq!(mac.standin.held(), Vec::<Value>::new());
    assert_eq!(mac.run(&["logout"]).body["revoked"], true);
}

#[test]
fn a_macos_login_is_kept_in_the_file_where_the_keychain_cannot_take_it() {
    let mac = Mac::new();
    for mode in ["locked", "drop", "readonly"] {
        mac.standin.mode(mode);
        let login = mac.log_in();
        assert_eq!(login.body["storedIn"], "file", "{mode}: {}", login.body);
        assert!(files_under(&mac.repo.config).contains(&mac.tokens()[0]));
        assert_eq!(mac.standin.held(), Vec::<Value>::new());
        mac.assert_no_secret_among_the_arguments();
    }
}

fn assert_named(reply: &Reply) {
    assert_eq!(outcome(reply), (26, "keychain-error"), "{}", reply.body);
    assert_eq!(reply.body["keychain"], "macos", "{}", reply.body);
}

#[test]
fn a_login_the_macos_keychain_holds_is_named_when_it_is_locked_and_never_moves_to_the_file() {
    let mac = Mac::new();
    assert_eq!(mac.log_in().body["storedIn"], "keychain");
    let kept = files_under(&mac.repo.config);
    mac.standin.mode("locked");
    let mark = mac.fake.mark();
    assert_named(&mac.run(&["whoami"]));
    assert_named(&mac.run(&["logout"]));
    assert_named(&mac.log_in());
    assert!(mac.fake.since(mark).is_empty(), "no code is handed out");
    assert_eq!(files_under(&mac.repo.config), kept);
    assert_eq!(mac.standin.held().len(), 1);
}

#[test]
fn the_file_can_be_forced_on_macos() {
    let mut mac = Mac::new();
    mac.env
        .vars
        .insert("NAPL_SYNC_CREDENTIALS".to_string(), "file".to_string());
    let login = mac.log_in();
    assert_eq!(login.body["storedIn"], "file", "{}", login.body);
    assert_eq!(mac.standin.arguments(), "");
    assert!(files_under(&mac.repo.config).contains(&mac.tokens()[0]));
}
