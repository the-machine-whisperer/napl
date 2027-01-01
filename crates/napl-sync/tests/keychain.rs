#![cfg(target_os = "linux")]

mod support;

use std::os::linux::net::SocketAddrExt as _;
use std::os::unix::net::{SocketAddr, UnixListener};
use std::sync::atomic::{AtomicU32, Ordering};

use sha2::Digest as _;

use serde_json::{json, Value};
use support::{files_under, napl_sync, to_hex, Fake, Ran, Repo, Standin};

struct Desktop {
    standin: Standin,
    path: String,
    address: String,
    _bus: UnixListener,
}

impl Desktop {
    fn new() -> Desktop {
        static SERIAL: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "napl-sync-test-{}-{}",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed)
        );
        let address = SocketAddr::from_abstract_name(name.as_bytes()).expect("address");
        let standin = Standin::new();
        Desktop {
            path: format!("{}:/usr/bin:/bin", standin.dir.path().display()),
            address: format!("unix:abstract={name},guid=0123"),
            standin,
            _bus: UnixListener::bind_addr(&address).expect("bus"),
        }
    }

    fn vars(&self) -> [(&str, &str); 3] {
        [
            ("PATH", &self.path),
            ("DBUS_SESSION_BUS_ADDRESS", &self.address),
            ("NAPL_SYNC_CREDENTIALS", ""),
        ]
    }

    fn run(&self, repo: &Repo, args: &[&str]) -> Ran {
        napl_sync(repo, args, &self.vars())
    }

    fn log_in(&self, repo: &Repo, fake: &Fake) -> Ran {
        let ran = self.run(repo, &["login", "--server", &fake.url]);
        assert_eq!(ran.code, 0, "{}{}", ran.out, ran.err);
        ran
    }
}

fn credentials_file(repo: &Repo) -> String {
    std::fs::read_to_string(repo.config.join("napl/credentials.json")).unwrap_or_default()
}

fn tokens(fake: &Fake) -> [String; 2] {
    let state = fake.state();
    [state.access.clone(), state.refresh.clone()]
}

fn assert_only_on_standard_input(standin: &Standin, fake: &Fake) {
    let arguments = standin.arguments();
    for token in tokens(fake) {
        assert!(!arguments.contains(&token), "{arguments}");
        assert!(!arguments.contains(&to_hex(&token)), "{arguments}");
        assert!(
            standin.input().contains(&to_hex(&token)),
            "the tool was given no token on standard input"
        );
    }
}

fn outcome(ran: &Ran) -> (i32, &str) {
    (ran.code, ran.body["outcome"].as_str().unwrap_or_default())
}

#[test]
fn login_keeps_the_tokens_in_the_secret_service_and_hands_them_over_on_standard_input() {
    let fake = Fake::start();
    let desktop = Desktop::new();
    let repo = Repo::new();
    let login = desktop.log_in(&repo, &fake);
    assert_eq!(login.body["storedIn"], "keychain", "{}", login.body);
    assert_only_on_standard_input(&desktop.standin, &fake);
    let held = desktop.standin.held();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0]["accessToken"], tokens(&fake)[0].as_str());
    assert!(desktop.standin.arguments().contains(&fake.url));
    for token in tokens(&fake) {
        assert!(!files_under(&repo.config).contains(&token));
        assert!(!login.shows(&token));
    }

    let me = desktop.run(&repo, &["whoami"]);
    assert_eq!(me.body["principal"], "p-1", "{}{}", me.out, me.err);

    let logout = desktop.run(&repo, &["logout"]);
    assert_eq!(
        (logout.code, logout.body["revoked"].as_bool()),
        (0, Some(true)),
        "{}",
        logout.body
    );
    assert_eq!(desktop.standin.held(), Vec::<Value>::new());
    let left: Value = serde_json::from_str(&credentials_file(&repo)).expect("file");
    assert_eq!(left["servers"], json!({}));
}

#[test]
fn without_secret_tool_or_a_session_bus_the_file_holds_the_tokens_and_login_says_so() {
    let fake = Fake::start();
    let desktop = Desktop::new();
    let empty = tempfile::tempdir().expect("tempdir");
    let nothing = empty.path().display().to_string();
    let relative = ".";
    let silent = format!("unix:path={}/no-bus", empty.path().display());
    let without: [Vec<(&str, &str)>; 5] = [
        vec![
            ("PATH", &nothing),
            ("DBUS_SESSION_BUS_ADDRESS", &desktop.address),
            ("NAPL_SYNC_CREDENTIALS", ""),
        ],
        vec![("PATH", &desktop.path), ("NAPL_SYNC_CREDENTIALS", "")],
        vec![
            ("PATH", &desktop.path),
            ("DBUS_SESSION_BUS_ADDRESS", &silent),
            ("NAPL_SYNC_CREDENTIALS", ""),
        ],
        vec![
            ("PATH", relative),
            ("DBUS_SESSION_BUS_ADDRESS", &desktop.address),
            ("NAPL_SYNC_CREDENTIALS", ""),
        ],
        vec![
            ("PATH", &desktop.path),
            ("DBUS_SESSION_BUS_ADDRESS", &desktop.address),
            ("NAPL_SYNC_CREDENTIALS", "file"),
        ],
    ];
    for vars in without {
        let repo = Repo::new();
        std::os::unix::fs::symlink(
            desktop.standin.tool("secret-tool"),
            repo.path().join("secret-tool"),
        )
        .expect("a secret-tool in the workspace");
        let login = napl_sync(&repo, &["login", "--server", &fake.url], &vars);
        assert_eq!(login.code, 0, "{vars:?}: {}{}", login.out, login.err);
        assert_eq!(login.body["storedIn"], "file", "{vars:?}: {}", login.body);
        assert!(credentials_file(&repo).contains(&tokens(&fake)[0]));
        assert_eq!(desktop.standin.arguments(), "", "{vars:?}");
        assert!(!repo.path().join("arguments").exists(), "{vars:?}");
    }
}

#[test]
fn a_session_bus_is_found_at_a_socket_path_and_in_the_runtime_directory() {
    let fake = Fake::start();
    let desktop = Desktop::new();
    let runtime = tempfile::tempdir().expect("tempdir");
    let handle = std::fs::File::open(runtime.path()).expect("dir");
    let short = format!(
        "/proc/{}/fd/{}",
        std::process::id(),
        std::os::fd::AsRawFd::as_raw_fd(&handle)
    );
    let _socket = UnixListener::bind(format!("{short}/bus")).expect("bus");
    let listed = format!("unix:path={short}/nothing;unix:path={short}/bus");
    for bus in [
        ("DBUS_SESSION_BUS_ADDRESS", listed.as_str()),
        ("XDG_RUNTIME_DIR", short.as_str()),
    ] {
        let repo = Repo::new();
        let login = napl_sync(
            &repo,
            &["login", "--server", &fake.url],
            &[("PATH", &desktop.path), bus, ("NAPL_SYNC_CREDENTIALS", "")],
        );
        assert_eq!(
            login.body["storedIn"], "keychain",
            "{bus:?}: {}{}",
            login.out, login.err
        );
    }
}

#[test]
fn a_login_in_the_file_is_found_and_moves_to_the_keychain_at_the_next_save() {
    let fake = Fake::start();
    let desktop = Desktop::new();
    let repo = Repo::logged_in(&fake);
    repo.commit("# Greet\n", "fn greet() {}\n");
    let [access, refresh] = tokens(&fake);
    assert!(credentials_file(&repo).contains(&refresh));

    let me = desktop.run(&repo, &["whoami"]);
    assert_eq!(me.body["principal"], "p-1", "{}{}", me.out, me.err);
    assert_eq!(desktop.standin.held(), Vec::<Value>::new());

    fake.state().access = "expired".to_string();
    let mark = fake.mark();
    let pushed = desktop.run(&repo, &["push"]);
    assert_eq!(
        outcome(&pushed),
        (0, "pushed"),
        "{}{}",
        pushed.out,
        pushed.err
    );
    let refreshes = fake
        .since(mark)
        .iter()
        .filter(|request| request.path == "/v1/auth/refresh")
        .count();
    assert_eq!(refreshes, 1);
    let file = credentials_file(&repo);
    for token in [&access, &refresh, &tokens(&fake)[0], &tokens(&fake)[1]] {
        assert!(!file.contains(token.as_str()), "{file}");
        assert!(!desktop.standin.arguments().contains(token.as_str()));
    }
    assert_eq!(
        desktop.standin.held()[0]["refreshToken"],
        tokens(&fake)[1].as_str()
    );
    assert_only_on_standard_input(&desktop.standin, &fake);
    let again = desktop.run(&repo, &["whoami"]);
    assert_eq!(again.body["principal"], "p-1", "{}", again.body);
}

fn refreshes(fake: &Fake, mark: usize) -> usize {
    fake.since(mark)
        .iter()
        .filter(|request| request.path == "/v1/auth/refresh")
        .count()
}

#[test]
fn an_existing_file_login_is_refreshed_in_the_file_where_no_secret_service_can_take_it() {
    let desktop = Desktop::new();
    for mode in ["none", "locked"] {
        desktop.standin.mode(mode);
        let fake = Fake::start();
        let repo = Repo::logged_in(&fake);
        repo.commit("# Greet\n", "fn greet() {}\n");
        let [_, spent] = tokens(&fake);
        fake.state().access = "expired".to_string();
        let mark = fake.mark();
        let pushed = desktop.run(&repo, &["push"]);
        assert_eq!(
            outcome(&pushed),
            (0, "pushed"),
            "{mode}: {}{}",
            pushed.out,
            pushed.err
        );
        assert_eq!(refreshes(&fake, mark), 1, "{mode}");
        let file = credentials_file(&repo);
        assert!(file.contains(&tokens(&fake)[1]), "{mode}: {file}");
        assert!(!file.contains(&spent), "{mode}: {file}");
        assert!(!file.contains("keychain"), "{mode}: {file}");
        let again = desktop.run(&repo, &["whoami"]);
        assert_eq!(again.body["principal"], "p-1", "{mode}: {}", again.body);
        assert_eq!(desktop.standin.held(), Vec::<Value>::new());
        let logout = desktop.run(&repo, &["logout"]);
        assert_eq!(logout.body["revoked"], true, "{mode}: {}", logout.body);
    }
}

#[test]
fn login_keeps_the_file_and_says_so_where_no_secret_service_can_take_the_token() {
    let fake = Fake::start();
    let desktop = Desktop::new();
    for mode in ["none", "locked", "full"] {
        desktop.standin.mode(mode);
        let repo = Repo::new();
        let login = desktop.run(&repo, &["login", "--server", &fake.url]);
        assert_eq!(
            (login.code, login.body["storedIn"].as_str()),
            (0, Some("file")),
            "{mode}: {}{}",
            login.out,
            login.err
        );
        assert!(credentials_file(&repo).contains(&tokens(&fake)[0]));
        for token in tokens(&fake) {
            assert!(!login.shows(&token), "{}{}", login.out, login.err);
            assert!(!login.shows(&to_hex(&token)), "{}{}", login.out, login.err);
        }
        assert_eq!(desktop.standin.held(), Vec::<Value>::new());
        assert_only_on_standard_input(&desktop.standin, &fake);
    }
}

fn assert_named(ran: &Ran, expected: (i32, &str)) {
    assert_eq!(outcome(ran), expected, "{}{}", ran.out, ran.err);
    assert_eq!(ran.body["keychain"], "secret-service", "{}", ran.body);
}

#[test]
fn a_login_the_keychain_holds_is_named_when_it_is_locked_or_gone_and_never_moves_to_the_file() {
    let fake = Fake::start();
    let desktop = Desktop::new();
    let repo = Repo::new();
    desktop.log_in(&repo, &fake);
    let kept = credentials_file(&repo);
    assert!(!kept.contains(&tokens(&fake)[0]));

    let bare = [("NAPL_SYNC_CREDENTIALS", "")];
    for (mode, vars) in [
        ("locked", &desktop.vars()[..]),
        ("none", &desktop.vars()[..]),
        ("", &bare[..]),
    ] {
        desktop.standin.mode(mode);
        let mark = fake.mark();
        for args in [
            &["whoami"][..],
            &["logout"],
            &["login", "--server", &fake.url],
        ] {
            let ran = napl_sync(&repo, args, vars);
            assert_named(&ran, (26, "keychain-error"));
            assert_eq!(credentials_file(&repo), kept, "{mode} {args:?}");
        }
        assert!(fake.since(mark).is_empty(), "{mode}: no code is handed out");
        assert_eq!(desktop.standin.held().len(), 1);
    }

    desktop.standin.mode("");
    let forced = napl_sync(
        &repo,
        &["whoami"],
        &[
            ("PATH", &desktop.path),
            ("DBUS_SESSION_BUS_ADDRESS", &desktop.address),
        ],
    );
    assert_named(&forced, (30, "unauthenticated"));

    desktop.standin.forget();
    assert_named(&desktop.run(&repo, &["whoami"]), (30, "unauthenticated"));
    let logout = desktop.run(&repo, &["logout"]);
    assert_eq!(
        (logout.code, logout.body["removed"].as_bool()),
        (0, Some(true)),
        "{}",
        logout.body
    );
    assert_eq!(logout.body["keychainItem"], "absent", "{}", logout.body);
}

#[test]
fn a_refresh_token_is_not_spent_when_the_keychain_that_holds_it_cannot_take_the_next() {
    let fake = Fake::start();
    let desktop = Desktop::new();
    let repo = Repo::new();
    desktop.log_in(&repo, &fake);
    let file = credentials_file(&repo);
    fake.state().access = "expired".to_string();
    desktop.standin.mode("readonly");
    let mark = fake.mark();
    let ran = desktop.run(&repo, &["whoami"]);
    assert_named(&ran, (26, "keychain-error"));
    assert_eq!(refreshes(&fake, mark), 0);
    assert_eq!(credentials_file(&repo), file);
    assert!(!ran.shows(&tokens(&fake)[1]));
    assert!(
        !ran.shows(&to_hex(&tokens(&fake)[1])),
        "{}{}",
        ran.out,
        ran.err
    );
}

#[test]
fn each_sign_in_of_one_server_has_a_keychain_entry_of_its_own() {
    let fake = Fake::start();
    let desktop = Desktop::new();
    let repo = Repo::new();
    fake.state()
        .invited
        .extend([("bob", vec!["alpha"]), ("bob", vec!["beta"])]);
    desktop.log_in(&repo, &fake);
    desktop.log_in(&repo, &fake);
    assert_eq!(desktop.standin.held().len(), 2);
    let file = credentials_file(&repo);
    let chains = fake.state().chains.clone();
    for chain in &chains {
        assert!(!file.contains(&chain.access), "{file}");
        assert!(!desktop.standin.arguments().contains(&chain.refresh));
    }

    fake.state().chains[0].access = "expired".to_string();
    let mark = fake.mark();
    let me = desktop.run(&repo, &["whoami", "--server", &fake.url]);
    assert_eq!(
        me.body["signIns"][1]["principal"], "bob",
        "{}{}",
        me.out, me.err
    );
    assert_eq!(refreshes(&fake, mark), 1);
    let spent: Vec<String> = fake
        .state()
        .chains
        .iter()
        .map(|c| c.refresh.clone())
        .collect();
    assert_ne!(spent[0], chains[0].refresh);
    assert_eq!(spent[1], chains[1].refresh);
    let mut held: Vec<String> = desktop
        .standin
        .held()
        .iter()
        .map(|item| {
            item["refreshToken"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .collect();
    held.sort();
    let mut expected = spent.clone();
    expected.sort();
    assert_eq!(held, expected);

    let out = desktop.run(&repo, &["logout", "--server", &fake.url]);
    assert_eq!(out.body["signIns"], 2, "{}{}", out.out, out.err);
    assert_eq!(desktop.standin.held(), Vec::<Value>::new());
}

#[test]
fn a_keychain_entry_of_the_earlier_form_is_one_sign_in() {
    let fake = Fake::start();
    let desktop = Desktop::new();
    let repo = Repo::new();
    fake.state().access = "earlier-access".to_string();
    let scope = sha2::Sha256::digest(repo.config.join("napl").to_string_lossy().as_bytes());
    let scope: String = scope.iter().map(|byte| format!("{byte:02x}")).collect();
    let item: String = format!("napl-sync:{} {}", &scope[..16], fake.url)
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let secret = json!({"accessToken": "earlier-access", "refreshToken": "earlier-refresh", "principal": "p-1"});
    std::fs::create_dir_all(desktop.standin.dir.path().join("items")).expect("items");
    std::fs::write(
        desktop.standin.dir.path().join("items").join(item),
        to_hex(&secret.to_string()),
    )
    .expect("item");
    std::fs::create_dir_all(repo.config.join("napl")).expect("config");
    let index = json!({"v": 1, "servers": {fake.url.as_str(): {"keychain": "secret-service"}}});
    std::fs::write(repo.config.join("napl/credentials.json"), index.to_string()).expect("index");
    let me = desktop.run(&repo, &["whoami", "--server", &fake.url]);
    assert_eq!(me.body["principal"], "p-1", "{}{}", me.out, me.err);
}
