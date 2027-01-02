use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use napl::contract::MIGRATED_FROM;
use napl::requires::{check, install_command, refusal_detail, Pin, PIN_FILE};
use serde_json::{json, Map, Value};

use crate::auth::{login, not_logged_in, open_session, token_session, Session};
use crate::config::{config_dir, data_dir, normalize_server};
use crate::contract::CONTRACT;
use crate::credentials::{file_store, keychain_store, CredentialStore};
use crate::filter::Filter;
use crate::http::{json_payload, new_http, Answer, Http};
use crate::keychain::{detect, forced_file};
use crate::outcome::{
    failed, filter_absent, object, success, unauthenticated, unavailable, usage, Failure, Reply,
    Result, EXIT_CONTRACT, EXIT_MOVED,
};
use crate::remote::{refused_by_server, Remote};
use crate::runner::run_loop;
use crate::service::{native, unit, Format};
use crate::signins::{ask, drop_replaced, me, signed_in, Asked};
use crate::workspace::{find_workspace, valid_project, Link, Workspace};

const DEFAULT_INTERVAL: u64 = 60;
const TOKEN_VAR: &str = "NAPL_SYNC_TOKEN";
const SERVER_VAR: &str = "NAPL_SYNC_SERVER";
const NEEDS_A_PERSON: [&str; 5] = ["login", "logout", "web", "invite", "token"];
const USAGE: [&str; 11] = [
    "napl-sync login --server <url>",
    "napl-sync logout [--server <url>]",
    "napl-sync whoami [--server <url>]",
    "napl-sync link --project <id> [--server <url>]",
    "napl-sync push [--dry-run] [--recheck]",
    "napl-sync pull",
    "napl-sync run [--interval <seconds>]",
    "napl-sync web [--server <url>] [--project <id>]",
    "napl-sync invite --principal <id> --role <role>",
    "napl-sync token --role <role> [--expires-in <seconds>]",
    "napl-sync service print [--interval <seconds>] [--format systemd|launchd]",
];
const SWITCHES: [&str; 2] = ["dry-run", "recheck"];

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
                    let key = key.into_string().ok()?;
                    match value.into_string() {
                        Ok(value) => Some((key, value)),
                        Err(raw) => (key == TOKEN_VAR || key == SERVER_VAR)
                            .then(|| (key, raw.to_string_lossy().into_owned())),
                    }
                })
                .collect(),
            exe: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("napl-sync")),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Host {
    pub security: Option<PathBuf>,
}

pub fn native_host() -> Host {
    Host {
        security: cfg!(target_os = "macos").then(|| PathBuf::from("/usr/bin/security")),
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

    fn required(&self, name: &str) -> Result<&str> {
        self.get(name)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| usage(format!("`{}` takes --{name}", self.command)))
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
        "invite" => &["principal", "role"],
        "token" => &["expires-in", "role"],
        "push" => &["dry-run", "recheck"],
        "pull" => &[],
        "run" => &["interval"],
        "service print" => &["interval", "format"],
        _ => return None,
    })
}

fn flag_of(word: &str) -> &str {
    word.split_once('=').map_or(word, |(flag, _)| flag)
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
    let accepted = allowed(&command)
        .ok_or_else(|| usage(format!("unknown command `{}`", flag_of(&command))))?;
    let mut flags = BTreeMap::new();
    while let Some(word) = words.next() {
        let name = word
            .strip_prefix("--")
            .filter(|name| *name == "workspace" || accepted.contains(name))
            .ok_or_else(|| usage(format!("`{command}` does not take `{}`", flag_of(word))))?;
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

fn store(env: &Env, host: &Host) -> Result<Box<dyn CredentialStore>> {
    let dir = config_dir(&env.vars)?;
    if forced_file(&env.vars) {
        return Ok(Box::new(file_store(dir)));
    }
    let keychain = detect(&env.vars, host.security.as_deref(), &dir);
    Ok(Box::new(keychain_store(file_store(dir), keychain)))
}

fn project_token(env: &Env) -> Result<Option<&str>> {
    let Some(token) = env.vars.get(TOKEN_VAR) else {
        return Ok(None);
    };
    let broken = token.is_empty()
        || token.chars().any(|character| {
            character.is_whitespace()
                || character.is_control()
                || character == char::REPLACEMENT_CHARACTER
        });
    if broken {
        return Err(usage(format!(
            "{TOKEN_VAR} is empty or holds whitespace or control characters"
        )));
    }
    Ok(Some(token))
}

fn comparable(server: &str) -> Option<String> {
    let normal = normalize_server(server).ok()?;
    let uri: hyper::Uri = normal.parse().ok()?;
    let scheme = uri.scheme_str()?;
    let authority = uri.authority()?.as_str().to_ascii_lowercase();
    let implied = if scheme == "https" { ":443" } else { ":80" };
    let authority = authority.strip_suffix(implied).unwrap_or(&authority);
    Some(format!("{scheme}://{authority}{}", uri.path()))
}

fn token_may_go_to(env: &Env, token: &str, server: &str) -> Result<()> {
    let named = env.vars.get(SERVER_VAR).filter(|value| !value.is_empty());
    let problem = match named {
        None => format!("{SERVER_VAR} is not set"),
        Some(value) => match comparable(value) {
            None => format!("{SERVER_VAR} does not hold a server URL"),
            Some(form) if comparable(server).as_ref() == Some(&form) => return Ok(()),
            Some(_) => format!("{SERVER_VAR} names {value}"),
        },
    };
    let message = format!(
        "{problem}, and this command would send {TOKEN_VAR} to {server}; set {SERVER_VAR} to the server the token is for"
    );
    Err(usage(message.replace(token, "[token]")))
}

fn link_still_allowed(env: &Env, found: &Workspace) -> Result<()> {
    match project_token(env)? {
        Some(token) => token_may_go_to(env, token, &found.link()?.server),
        None => Ok(()),
    }
}

fn with_session<T>(
    env: &Env,
    host: &Host,
    http: &Http,
    link: &Link,
    act: &mut dyn FnMut(&Session<'_>) -> Result<T>,
) -> Result<T> {
    if let Some(token) = project_token(env)? {
        token_may_go_to(env, token, &link.server)?;
        return act(&token_session(http, &link.server, token));
    }
    let credentials = store(env, host)?;
    signed_in(
        http,
        credentials.as_ref(),
        &link.server,
        Some(&link.project),
        act,
    )
}

fn pin_refusal(pin: &Pin, writes_the_store: bool) -> Option<Failure> {
    let refused = match pin {
        Pin::Absent | Pin::Ok => false,
        Pin::Behind { .. } => writes_the_store,
        Pin::Mismatch { .. } | Pin::Invalid(_) => true,
    };
    if !refused {
        return None;
    }
    let failure = Failure::new(
        "unsupported-version",
        EXIT_CONTRACT,
        refusal_detail(pin).unwrap_or_default(),
    )
    .with("install", json!(install_command(pin)))
    .with("pin", json!(PIN_FILE));
    Some(match pin {
        Pin::Behind { .. } => failure
            .with("storeContract", json!(MIGRATED_FROM))
            .with("requiredContract", json!(CONTRACT))
            .with("hint", json!(install_command(pin))),
        _ => failure,
    })
}

fn answered(answer: &Answer) -> Result<Value> {
    if answer.status != 200 {
        return Err(refused_by_server(answer));
    }
    serde_json::from_slice(&answer.body)
        .map_err(|_| unavailable("the server answered something that is not JSON"))
}

fn text_of<'a>(body: &'a Value, key: &str) -> Result<&'a str> {
    body[key]
        .as_str()
        .ok_or_else(|| unavailable(format!("the answer has no `{key}`")))
}

fn named_server(args: &Args, env: &Env) -> Result<String> {
    match args.get("server") {
        Some(given) => normalize_server(given),
        None => Ok(workspace(args, env)?.link()?.server),
    }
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

fn http_for(args: &Args, env: &Env) -> Result<Http> {
    let mut http = new_http()?;
    if args.get("dry-run").is_none() {
        if let Ok(found) = workspace(args, env) {
            http.keep_notices_in(found);
        }
    }
    Ok(http)
}

fn say(line: &str) {
    eprintln!("{line}");
}

fn log_in(args: &Args, env: &Env, host: &Host) -> Result<Reply> {
    let given = args
        .get("server")
        .ok_or_else(|| usage("login takes --server <url>"))?;
    let server = normalize_server(given)?;
    let http = http_for(args, env)?;
    let credentials = store(env, host)?;
    credentials.probe(&server)?;
    let logged = login(&http, credentials.as_ref(), &server, &mut say)?;
    if !logged.older.is_empty() {
        drop_replaced(
            &http,
            credentials.as_ref(),
            &server,
            &logged.id,
            &logged.older,
        );
    }
    Ok(success(
        object(json!({
            "server": server,
            "principal": logged.credential.principal,
            "storedIn": credentials.stored_in(&server, &logged.id)?,
        })),
        "logged-in",
    ))
}

fn revoke(session: &Session<'_>) -> Result<bool> {
    let answer = session.send(hyper::Method::POST, "/v1/auth/revoke", None)?;
    Ok(answer.status == 204 || answer.status == 200)
}

fn log_out(args: &Args, env: &Env, host: &Host) -> Result<Reply> {
    let credentials = store(env, host)?;
    let server = server(args, env, credentials.as_ref())?;
    let held: Vec<String> = credentials
        .sign_ins(&server)?
        .into_iter()
        .map(|sign_in| sign_in.id)
        .collect();
    if held.is_empty() {
        return Ok(success(
            object(json!({"server": server, "removed": false, "signIns": 0})),
            "logged-out",
        ));
    }
    for id in &held {
        match credentials.load(&server, id) {
            Err(failure) if !failure.extra.contains_key("keychainItem") => return Err(failure),
            _ => {}
        }
    }
    let http = http_for(args, env)?;
    let revoked: Vec<Result<bool>> = held
        .iter()
        .map(|id| {
            open_session(&http, credentials.as_ref(), &server, id)
                .and_then(|session| revoke(&session))
        })
        .collect();
    {
        let _guard = credentials.lock()?;
        for id in &held {
            credentials.remove(&server, id)?;
        }
    }
    let mut body = Map::new();
    let mut all_revoked = true;
    for answer in revoked {
        match answer {
            Ok(revoked) => all_revoked &= revoked,
            Err(failure) if failure.outcome == "unauthenticated" => {
                all_revoked = false;
                body.extend(failure.extra);
            }
            Err(failure) => {
                return Err(failure
                    .with("removed", json!(true))
                    .with("signIns", json!(held.len())))
            }
        }
    }
    body.extend(object(json!({
        "server": server,
        "removed": true,
        "revoked": all_revoked,
        "signIns": held.len(),
    })));
    Ok(success(body, "logged-out"))
}

fn one_of_several(
    http: &Http,
    credentials: &dyn CredentialStore,
    server: &str,
) -> Result<Map<String, Value>> {
    let mut shown = Vec::new();
    let mut answered = false;
    let mut first_failure = None;
    for sign_in in credentials.sign_ins(server)? {
        match ask(http, credentials, server, &sign_in.id) {
            Asked::Answered(answer) => {
                answered = true;
                shown.push(
                    json!({"principal": answer["principal"], "projects": answer["projects"]}),
                );
            }
            Asked::Gone(failure) | Asked::Unknown(failure) => {
                shown.push(json!({
                    "principal": sign_in.principal,
                    "outcome": failure.outcome,
                    "detail": failure.detail,
                }));
                first_failure.get_or_insert(failure);
            }
        }
    }
    match first_failure {
        Some(failure) if !answered => Err(failure),
        _ => Ok(object(json!({"server": server, "signIns": shown}))),
    }
}

fn one_answer(server: &str, answer: &Value) -> Map<String, Value> {
    object(
        json!({"server": server, "principal": answer["principal"], "projects": answer["projects"]}),
    )
}

fn who_am_i(args: &Args, env: &Env, host: &Host) -> Result<Reply> {
    if let Some(token) = project_token(env)? {
        let server = named_server(args, env)?;
        let http = http_for(args, env)?;
        token_may_go_to(env, token, &server)?;
        let answer = me(&token_session(&http, &server, token))?;
        return Ok(success(one_answer(&server, &answer), "success"));
    }
    let credentials = store(env, host)?;
    let server = server(args, env, credentials.as_ref())?;
    let http = http_for(args, env)?;
    let body = match credentials.sign_ins(&server)?.as_slice() {
        [] => return Err(not_logged_in(&server)),
        [only] => {
            let session = open_session(&http, credentials.as_ref(), &server, &only.id)?;
            one_answer(&server, &me(&session)?)
        }
        _ => one_of_several(&http, credentials.as_ref(), &server)?,
    };
    Ok(success(body, "success"))
}

fn web_link(args: &Args, env: &Env, host: &Host) -> Result<Reply> {
    let credentials = store(env, host)?;
    let server = server(args, env, credentials.as_ref())?;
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
    let http = http_for(args, env)?;
    let body = match &project {
        Some(project) => json!({"v": 1, "project": project}),
        None => json!({"v": 1}),
    };
    let made = signed_in(
        &http,
        credentials.as_ref(),
        &server,
        project.as_deref(),
        &mut |session| {
            answered(&session.send_unrepeated(
                hyper::Method::POST,
                "/v1/auth/web-links",
                Some(&json_payload(body.to_string().into_bytes())),
            )?)
        },
    )?;
    let url = text_of(&made, "url")?;
    say(&format!(
        "Open {url} within five minutes to sign in. The link works once."
    ));
    let mut reply = object(json!({"server": server, "url": url, "expiresIn": made["expiresIn"]}));
    if let Some(project) = project {
        reply.insert("project".to_string(), json!(project));
    }
    Ok(success(reply, "web-link"))
}

fn ask_as_owner(
    args: &Args,
    env: &Env,
    host: &Host,
    route: &str,
    body: &Value,
) -> Result<(Link, Value)> {
    let link = workspace(args, env)?.link()?;
    let http = http_for(args, env)?;
    let credentials = store(env, host)?;
    let made = signed_in(
        &http,
        credentials.as_ref(),
        &link.server,
        Some(&link.project),
        &mut |session| {
            answered(&session.send_unrepeated(
                hyper::Method::POST,
                &format!("/v1/p/{}/{route}", link.project),
                Some(&json_payload(body.to_string().into_bytes())),
            )?)
        },
    )?;
    Ok((link, made))
}

fn invite(args: &Args, env: &Env, host: &Host) -> Result<Reply> {
    let principal = args.required("principal")?;
    let role = args.required("role")?;
    let body = json!({"principal": principal, "role": role});
    let (link, made) = ask_as_owner(args, env, host, "invitations", &body)?;
    Ok(success(
        object(json!({
            "server": link.server,
            "project": link.project,
            "principal": principal,
            "role": role,
            "url": text_of(&made, "url")?,
            "expiresIn": made["expiresIn"],
        })),
        "invited",
    ))
}

fn mint(args: &Args, env: &Env, host: &Host) -> Result<Reply> {
    let role = args.required("role")?;
    let mut body = json!({"role": role});
    if let Some(given) = args.get("expires-in") {
        let seconds = given
            .parse::<u64>()
            .ok()
            .filter(|seconds| *seconds > 0)
            .ok_or_else(|| usage("--expires-in takes whole seconds, 1 or more"))?;
        body["expiresIn"] = json!(seconds);
    }
    let (link, made) = ask_as_owner(args, env, host, "tokens", &body)?;
    Ok(success(
        object(json!({
            "server": link.server,
            "project": link.project,
            "role": role,
            "token": text_of(&made, "token")?,
        })),
        "token-minted",
    ))
}

fn link(args: &Args, env: &Env, host: &Host) -> Result<Reply> {
    let project = args
        .get("project")
        .ok_or_else(|| usage("link takes --project <id>"))?;
    if !valid_project(project) {
        return Err(usage(
            "a project id is letters, digits, dot, underscore or hyphen",
        ));
    }
    let found = workspace(args, env)?;
    let credentials = store(env, host)?;
    let link = Link {
        server: server(args, env, credentials.as_ref())?,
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
    host: &Host,
    writes_the_store: bool,
    act: impl Fn(&Workspace, &Remote<'_>) -> Result<T>,
) -> Result<T> {
    let found = workspace(args, env)?;
    if let Some(refusal) = pin_refusal(&check(&found.root), writes_the_store) {
        return Err(refusal);
    }
    let link = found.link()?;
    let http = http_for(args, env)?;
    with_session(env, host, &http, &link, &mut |session| {
        act(
            &found,
            &Remote {
                session,
                project: link.project.clone(),
            },
        )
    })
}

fn replied((outcome, body): (&'static str, Map<String, Value>)) -> Reply {
    success(body, outcome)
}

fn push(args: &Args, env: &Env, host: &Host, filter: &Filter) -> Result<Reply> {
    with_remote(args, env, host, false, |found, remote| {
        let dry_run = args.get("dry-run").is_some();
        let recheck = args.get("recheck").is_some();
        crate::push::push(found, remote, filter, dry_run, recheck).map(replied)
    })
}

fn pull(args: &Args, env: &Env, host: &Host) -> Result<Reply> {
    with_remote(args, env, host, true, |found, remote| {
        crate::pull::pull(found, remote).map(replied)
    })
}

fn cycle(
    found: &Workspace,
    remote: &Remote<'_>,
    filter: &Filter,
    pull_refused: Option<&Failure>,
) -> Result<Value> {
    let pushed = crate::push::push(found, remote, filter, false, false).map(replied);
    let pulled = || {
        crate::pull::pull(found, remote)
            .map(replied)
            .map(|reply| reply.body)
    };
    let and_pulled = |push: Value| match pull_refused {
        Some(refusal) => Err(refusal.clone().with("push", push)),
        None => Ok(json!({"push": push, "pull": pulled()?})),
    };
    match pushed {
        Ok(reply) => and_pulled(reply.body),
        Err(failure) if failure.exit_code == EXIT_MOVED => and_pulled(failed(failure).body),
        Err(failure)
            if matches!(
                failure.outcome,
                "secret-detected" | "refused" | "resource-limit"
            ) =>
        {
            let pulled = match pull_refused {
                Some(refusal) => failed(refusal.clone()).body,
                None => pulled()?,
            };
            Err(failure.with("pull", pulled))
        }
        Err(failure) => Err(failure),
    }
}

fn login_is_readable(env: &Env, host: &Host, server: &str) -> Result<()> {
    let credentials = store(env, host)?;
    if let [only] = credentials.sign_ins(server)?.as_slice() {
        credentials.load(server, &only.id)?;
    }
    Ok(())
}

fn run_forever(args: &Args, env: &Env, host: &Host, filter: &Filter) -> Result<Reply> {
    let interval = Duration::from_secs(args.interval()?);
    let found = workspace(args, env)?;
    let link = found.link()?;
    if project_token(env)?.is_none() {
        login_is_readable(env, host, &link.server)?;
    }
    let http = http_for(args, env)?;
    let body = run_loop(
        &http,
        interval,
        &mut || {
            let pin = check(&found.root);
            if let Some(refusal) = pin_refusal(&pin, false) {
                return Err(refusal);
            }
            let pull_refused = pin_refusal(&pin, true);
            link_still_allowed(env, &found)?;
            with_session(env, host, &http, &link, &mut |session| {
                let remote = Remote {
                    session,
                    project: link.project.clone(),
                };
                cycle(&found, &remote, filter, pull_refused.as_ref())
            })
        },
        &mut |report| say(&report.to_string()),
    )?;
    Ok(success(body, "stopped"))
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

fn dispatch(args: &Args, env: &Env, host: &Host, filter: Option<&Filter>) -> Result<Reply> {
    if NEEDS_A_PERSON.contains(&args.command.as_str()) && env.vars.contains_key(TOKEN_VAR) {
        return Err(usage(format!(
            "`{}` needs a person's login and not a project token; unset {TOKEN_VAR}",
            args.command
        )));
    }
    match args.command.as_str() {
        "login" => log_in(args, env, host),
        "logout" => log_out(args, env, host),
        "whoami" => who_am_i(args, env, host),
        "link" => link(args, env, host),
        "push" => push(args, env, host, require(filter)?),
        "pull" => pull(args, env, host),
        "run" => run_forever(args, env, host, require(filter)?),
        "web" => web_link(args, env, host),
        "invite" => invite(args, env, host),
        "token" => mint(args, env, host),
        "service print" => print_service(args, env),
        other => Err(usage(format!("unknown command `{other}`"))),
    }
}

pub fn run(argv: &[String], env: &Env, filter: Option<&Filter>) -> Reply {
    run_on(&native_host(), argv, env, filter)
}

pub fn run_on(host: &Host, argv: &[String], env: &Env, filter: Option<&Filter>) -> Reply {
    if matches!(
        argv.first().map(String::as_str),
        Some("help" | "--help" | "-h")
    ) {
        return success(object(json!({"usage": USAGE})), "success");
    }
    let result: std::result::Result<Reply, Failure> = parse(argv)
        .and_then(|args| dispatch(&args, env, host, filter))
        .map_err(|failure| {
            if failure.outcome == "usage" {
                failure.with("usage", json!(USAGE))
            } else {
                failure
            }
        });
    result.unwrap_or_else(failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_case_of_the_host_and_the_implied_port_are_folded() {
        for (one, other) in [
            ("https://Sync.Example.org/", "https://sync.example.org:443"),
            ("http://localhost:80", "http://LOCALHOST"),
            ("https://[::1]:443/a/", "https://[::1]/a"),
        ] {
            assert_eq!(comparable(one), comparable(other), "{one} {other}");
        }
        for (one, other) in [
            ("https://h:80", "https://h"),
            ("http://localhost:443", "http://localhost"),
            ("https://h/a", "https://h/A"),
            ("https://h", "https://h."),
        ] {
            assert_ne!(comparable(one), comparable(other), "{one} {other}");
        }
    }
}
