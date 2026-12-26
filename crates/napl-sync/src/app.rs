use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::auth::{login, open_session, Session};
use crate::config::{config_dir, data_dir, normalize_server};
use crate::credentials::{file_store, CredentialStore, FileStore};
use crate::filter::Filter;
use crate::http::{json_payload, new_http};
use crate::outcome::{
    failed, filter_absent, object, success, unauthenticated, usage, Failure, Reply, Result,
    EXIT_MOVED, EXIT_REFUSED,
};
use crate::remote::{refused_by_server, Remote};
use crate::runner::run_loop;
use crate::service::{native, unit, Format};
use crate::workspace::{find_workspace, valid_project, Link, Workspace};

const DEFAULT_INTERVAL: u64 = 60;
const USAGE: [&str; 9] = [
    "napl-sync login --server <url>",
    "napl-sync logout [--server <url>]",
    "napl-sync whoami [--server <url>]",
    "napl-sync link --project <id> [--server <url>]",
    "napl-sync push [--dry-run]",
    "napl-sync pull",
    "napl-sync run [--interval <seconds>]",
    "napl-sync web [--server <url>] [--project <id>]",
    "napl-sync service print [--interval <seconds>] [--format systemd|launchd]",
];
const SWITCHES: [&str; 1] = ["dry-run"];

#[derive(Debug, Clone)]
pub struct Env {
    pub cwd: PathBuf,
    pub vars: BTreeMap<String, String>,
    pub exe: PathBuf,
}

impl Env {
    pub fn from_process() -> Env {
        Env {
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            vars: std::env::vars_os()
                .filter_map(|(key, value)| {
                    Some((key.into_string().ok()?, value.into_string().ok()?))
                })
                .collect(),
            exe: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("napl-sync")),
        }
    }
}

struct Args {
    command: String,
    flags: BTreeMap<String, String>,
}

impl Args {
    fn get(&self, name: &str) -> Option<&str> {
        self.flags.get(name).map(String::as_str)
    }

    fn interval(&self) -> Result<u64> {
        match self.get("interval") {
            None => Ok(DEFAULT_INTERVAL),
            Some(text) => text
                .parse()
                .ok()
                .filter(|seconds| (1..=86_400).contains(seconds))
                .ok_or_else(|| usage("--interval takes whole seconds from 1 to 86400")),
        }
    }
}

fn allowed(command: &str) -> Option<&'static [&'static str]> {
    Some(match command {
        "login" | "logout" | "whoami" => &["server"],
        "link" | "web" => &["project", "server"],
        "push" => &["dry-run"],
        "pull" => &[],
        "run" => &["interval"],
        "service print" => &["interval", "format"],
        _ => return None,
    })
}

fn parse(argv: &[String]) -> Result<Args> {
    let mut words = argv.iter().peekable();
    let mut command = words
        .next()
        .cloned()
        .ok_or_else(|| usage("name a command"))?;
    if command == "service" {
        let sub = words.next().ok_or_else(|| usage("service takes `print`"))?;
        command = format!("service {sub}");
    }
    let accepted =
        allowed(&command).ok_or_else(|| usage(format!("unknown command `{command}`")))?;
    let mut flags = BTreeMap::new();
    while let Some(word) = words.next() {
        let name = word
            .strip_prefix("--")
            .filter(|name| *name == "workspace" || accepted.contains(name))
            .ok_or_else(|| usage(format!("`{command}` does not take `{word}`")))?;
        let value = if SWITCHES.contains(&name) {
            String::new()
        } else {
            words
                .next()
                .filter(|value| !value.starts_with("--"))
                .cloned()
                .ok_or_else(|| usage(format!("--{name} takes a value")))?
        };
        flags.insert(name.to_string(), value);
    }
    Ok(Args { command, flags })
}

fn workspace(args: &Args, env: &Env) -> Result<Workspace> {
    let found = find_workspace(&env.cwd, args.get("workspace"))?;
    let data = data_dir(&env.vars, &found.root);
    Ok(Workspace { data, ..found })
}

fn store(env: &Env) -> Result<FileStore> {
    Ok(file_store(config_dir(&env.vars)?))
}

fn server(args: &Args, env: &Env, credentials: &dyn CredentialStore) -> Result<String> {
    if let Some(given) = args.get("server") {
        return normalize_server(given);
    }
    if let Ok(link) = workspace(args, env).and_then(|found| found.link()) {
        return Ok(link.server);
    }
    match credentials.servers()?.as_slice() {
        [only] => Ok(only.clone()),
        [] => Err(unauthenticated(
            "not logged in; run napl-sync login --server <url>",
        )),
        _ => Err(usage(
            "more than one server is logged in; name one with --server",
        )),
    }
}

fn say(line: &str) {
    eprintln!("{line}");
}

fn log_in(args: &Args, env: &Env) -> Result<Reply> {
    let given = args
        .get("server")
        .ok_or_else(|| usage("login takes --server <url>"))?;
    let server = normalize_server(given)?;
    let http = new_http()?;
    let credentials = store(env)?;
    let credential = login(&http, &credentials, &server, &mut say)?;
    Ok(success(
        object(json!({"server": server, "principal": credential.principal})),
        "logged-in",
    ))
}

fn revoke(session: &Session<'_>) -> Result<bool> {
    let answer = session.send(hyper::Method::POST, "/v1/auth/revoke", None)?;
    Ok(answer.status == 204 || answer.status == 200)
}

fn log_out(args: &Args, env: &Env) -> Result<Reply> {
    let credentials = store(env)?;
    let server = server(args, env, &credentials)?;
    if credentials.load(&server)?.is_none() {
        return Ok(success(
            object(json!({"server": server, "removed": false})),
            "logged-out",
        ));
    }
    let http = new_http()?;
    let revoked = open_session(&http, &credentials, &server).and_then(|session| revoke(&session));
    {
        let _guard = credentials.lock()?;
        credentials.remove(&server)?;
    }
    match revoked {
        Ok(revoked) => Ok(success(
            object(json!({"server": server, "removed": true, "revoked": revoked})),
            "logged-out",
        )),
        Err(failure) if failure.outcome == "unauthenticated" => Ok(success(
            object(json!({"server": server, "removed": true, "revoked": false})),
            "logged-out",
        )),
        Err(failure) => Err(failure.with("removed", json!(true))),
    }
}

fn who_am_i(args: &Args, env: &Env) -> Result<Reply> {
    let credentials = store(env)?;
    let server = server(args, env, &credentials)?;
    let http = new_http()?;
    let session = open_session(&http, &credentials, &server)?;
    let answer = session.send(hyper::Method::GET, "/v1/auth/me", None)?;
    if answer.status != 200 {
        return Err(Failure::new(
            "refused",
            EXIT_REFUSED,
            format!("the server answered {} to whoami", answer.status),
        ));
    }
    let me: Value = serde_json::from_slice(&answer.body).map_err(|_| {
        crate::outcome::unavailable("the server answered something that is not JSON")
    })?;
    Ok(success(
        object(json!({"server": server, "principal": me["principal"], "projects": me["projects"]})),
        "success",
    ))
}

fn web_link(args: &Args, env: &Env) -> Result<Reply> {
    let credentials = store(env)?;
    let server = server(args, env, &credentials)?;
    let linked = workspace(args, env)
        .and_then(|found| found.link())
        .ok()
        .filter(|link| link.server == server)
        .map(|link| link.project);
    let project = args.get("project").map(str::to_string).or(linked);
    if project
        .as_deref()
        .is_some_and(|project| !valid_project(project))
    {
        return Err(usage(
            "a project id is letters, digits, dot, underscore or hyphen",
        ));
    }
    let http = new_http()?;
    let session = open_session(&http, &credentials, &server)?;
    let body = match &project {
        Some(project) => json!({"v": 1, "project": project}),
        None => json!({"v": 1}),
    };
    let answer = session.send(
        hyper::Method::POST,
        "/v1/auth/web-links",
        Some(&json_payload(body.to_string().into_bytes())),
    )?;
    if answer.status != 200 {
        return Err(refused_by_server(&answer));
    }
    let made: Value = serde_json::from_slice(&answer.body).map_err(|_| {
        crate::outcome::unavailable("the server answered something that is not JSON")
    })?;
    let url = made["url"]
        .as_str()
        .ok_or_else(|| crate::outcome::unavailable("the answer has no `url`"))?;
    say(&format!(
        "Open {url} within five minutes to sign in. The link works once."
    ));
    let mut reply = object(json!({"server": server, "url": url, "expiresIn": made["expiresIn"]}));
    if let Some(project) = project {
        reply.insert("project".to_string(), json!(project));
    }
    Ok(success(reply, "web-link"))
}

fn link(args: &Args, env: &Env) -> Result<Reply> {
    let project = args
        .get("project")
        .ok_or_else(|| usage("link takes --project <id>"))?;
    if !valid_project(project) {
        return Err(usage(
            "a project id is letters, digits, dot, underscore or hyphen",
        ));
    }
    let found = workspace(args, env)?;
    let credentials = store(env)?;
    let link = Link {
        server: server(args, env, &credentials)?,
        project: project.to_string(),
    };
    found.write_link(&link)?;
    Ok(success(
        object(
            json!({"server": link.server, "project": link.project, "path": ".napl/remote.json"}),
        ),
        "linked",
    ))
}

fn with_remote<T>(
    args: &Args,
    env: &Env,
    act: impl FnOnce(&Workspace, &Remote<'_>) -> Result<T>,
) -> Result<T> {
    let found = workspace(args, env)?;
    let link = found.link()?;
    let http = new_http()?;
    let credentials = store(env)?;
    let session = open_session(&http, &credentials, &link.server)?;
    act(
        &found,
        &Remote {
            session: &session,
            project: link.project,
        },
    )
}

fn replied((outcome, body): (&'static str, Map<String, Value>)) -> Reply {
    success(body, outcome)
}

fn push(args: &Args, env: &Env, filter: &Filter) -> Result<Reply> {
    with_remote(args, env, |found, remote| {
        crate::push::push(found, remote, filter, args.get("dry-run").is_some()).map(replied)
    })
}

fn pull(args: &Args, env: &Env) -> Result<Reply> {
    with_remote(args, env, |found, remote| {
        crate::pull::pull(found, remote).map(replied)
    })
}

fn cycle(found: &Workspace, remote: &Remote<'_>, filter: &Filter) -> Result<Value> {
    let pushed = crate::push::push(found, remote, filter, false).map(replied);
    let pulled = || {
        crate::pull::pull(found, remote)
            .map(replied)
            .map(|reply| reply.body)
    };
    match pushed {
        Ok(reply) => Ok(json!({"push": reply.body, "pull": pulled()?})),
        Err(failure) if failure.exit_code == EXIT_MOVED => {
            Ok(json!({"push": failed(failure).body, "pull": pulled()?}))
        }
        Err(failure)
            if matches!(
                failure.outcome,
                "secret-detected" | "refused" | "resource-limit"
            ) =>
        {
            let pulled = pulled()?;
            Err(failure.with("pull", pulled))
        }
        Err(failure) => Err(failure),
    }
}

fn run_forever(args: &Args, env: &Env, filter: &Filter) -> Result<Reply> {
    let interval = Duration::from_secs(args.interval()?);
    with_remote(args, env, |found, remote| {
        let body = run_loop(
            remote.session.http,
            interval,
            &mut || cycle(found, remote, filter),
            &mut |report| say(&report.to_string()),
        )?;
        Ok(success(body, "stopped"))
    })
}

fn print_service(args: &Args, env: &Env) -> Result<Reply> {
    let format = match args.get("format") {
        None => native(),
        Some("systemd") => Format::Systemd,
        Some("launchd") => Format::Launchd,
        Some(other) => return Err(usage(format!("unknown service format `{other}`"))),
    };
    let found = workspace(args, env)?;
    let printed = unit(format, &env.exe, &found.root, args.interval()?);
    Ok(success(
        object(json!({
            "format": if format == Format::Systemd { "systemd" } else { "launchd" },
            "installPath": printed.install_path,
            "content": printed.content,
        })),
        "success",
    ))
}

fn require(filter: Option<&Filter>) -> Result<&Filter> {
    filter.ok_or_else(filter_absent)
}

fn dispatch(args: &Args, env: &Env, filter: Option<&Filter>) -> Result<Reply> {
    match args.command.as_str() {
        "login" => log_in(args, env),
        "logout" => log_out(args, env),
        "whoami" => who_am_i(args, env),
        "link" => link(args, env),
        "push" => push(args, env, require(filter)?),
        "pull" => pull(args, env),
        "run" => run_forever(args, env, require(filter)?),
        "web" => web_link(args, env),
        "service print" => print_service(args, env),
        other => Err(usage(format!("unknown command `{other}`"))),
    }
}

pub fn run(argv: &[String], env: &Env, filter: Option<&Filter>) -> Reply {
    if matches!(
        argv.first().map(String::as_str),
        Some("help" | "--help" | "-h")
    ) {
        return success(object(json!({"usage": USAGE})), "success");
    }
    let result: std::result::Result<Reply, Failure> = parse(argv)
        .and_then(|args| dispatch(&args, env, filter))
        .map_err(|failure| {
            if failure.outcome == "usage" {
                failure.with("usage", json!(USAGE))
            } else {
                failure
            }
        });
    result.unwrap_or_else(failed)
}
