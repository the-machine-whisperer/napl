use napl_sync_api::auth::AuthMode;
use napl_sync_api::db::Db;
use napl_sync_api::listener::{Listener, Peer};
use napl_sync_api::maintenance::Switch;
use napl_sync_api::query::{run_evaluator, run_viewer, QueryConfig};
use napl_sync_api::s3::{ObjectStore, S3Config};
use napl_sync_api::server::{router, App, Settings};
use napl_sync_api::transport::Transport;
use napl_sync_api::{collect, device, erasure, invitation, maintenance};
use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

const USAGE: &str = "usage: napl-sync-api [serve] [--listen <addr>] [--auth open|token] [--public-url <url>] [--client-address-header <name>] [--q-timeout <seconds>] [--project-quota-bytes <n>] [--no-migrate]
       napl-sync-api migrate
       napl-sync-api provision --project <id> --org <org> [--owner <principal> [--public-url <url>]]
       napl-sync-api freeze|thaw --project <id>|--all
       napl-sync-api suspend|resume --project <id>
       napl-sync-api quota --project <id> --bytes <n>
       napl-sync-api approve <userCode> --principal <id>
       napl-sync-api erase --principal <id>
       napl-sync-api gc [--older-than-days <n>]

Every command takes --allow-plaintext, for development only: it lets the database and the bucket be reached without TLS off loopback.
Environment: SYNC_CAS_DATABASE_URL, SYNC_CAS_ADMIN_DATABASE_URL (optional), SYNC_CAS_S3_ENDPOINT, SYNC_CAS_S3_BUCKET, SYNC_CAS_S3_ACCESS_KEY, SYNC_CAS_S3_SECRET_KEY, SYNC_CAS_CA_FILE (optional, PEM roots to trust)";
const DEFAULT_LISTEN: &str = "127.0.0.1:8787";

fn env(name: &str) -> Result<String, String> {
    std::env::var(name).map_err(|_| format!("{name} is not set"))
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|arg| arg == name)
        .and_then(|at| args.get(at + 1))
        .cloned()
}

fn required(args: &[String], name: &str) -> Result<String, String> {
    flag(args, name).ok_or_else(|| format!("{name} is required"))
}

fn transport(args: &[String]) -> Result<Transport, String> {
    let roots = match std::env::var("SYNC_CAS_CA_FILE") {
        Ok(path) if !path.is_empty() => Some(
            std::fs::read(&path).map_err(|error| format!("SYNC_CAS_CA_FILE {path}: {error}"))?,
        ),
        _ => None,
    };
    let allow = args.iter().any(|arg| arg == "--allow-plaintext");
    if allow {
        eprintln!("--allow-plaintext: the database and the bucket may be reached without TLS; use it for development only");
    }
    Transport::new(allow, roots.as_deref())
}

async fn database(transport: &Transport) -> Result<Db, String> {
    let admin = std::env::var("SYNC_CAS_ADMIN_DATABASE_URL").ok();
    if admin.is_none() {
        eprintln!("SYNC_CAS_ADMIN_DATABASE_URL is not set: the service switches to a restricted role on its connections");
    }
    let db = Db::connect(&env("SYNC_CAS_DATABASE_URL")?, admin.as_deref(), transport)?;
    db.migrate().await?;
    Ok(db)
}

/// The same for an operator's command, whose connections nobody waits for.
async fn operators_database(transport: &Transport) -> Result<Db, String> {
    Ok(database(transport).await?.unattended())
}

fn object_store(transport: &Transport) -> Result<ObjectStore, String> {
    let config = S3Config {
        endpoint: env("SYNC_CAS_S3_ENDPOINT")?,
        bucket: env("SYNC_CAS_S3_BUCKET")?,
        access_key: env("SYNC_CAS_S3_ACCESS_KEY")?,
        secret_key: env("SYNC_CAS_S3_SECRET_KEY")?,
    };
    ObjectStore::new(&config, transport)
}

fn auth_mode(args: &[String]) -> Result<AuthMode, String> {
    match flag(args, "--auth").as_deref() {
        None | Some("token") => Ok(AuthMode::Token),
        Some("open") => Ok(AuthMode::Open),
        Some(other) => Err(format!("--auth takes open or token, not {other}")),
    }
}

fn bytes(args: &[String], name: &str) -> Result<Option<i64>, String> {
    flag(args, name)
        .map(|text| {
            text.parse::<i64>()
                .ok()
                .filter(|bytes| *bytes >= 0)
                .ok_or_else(|| format!("{name} takes a number of bytes, 0 or more"))
        })
        .transpose()
}

fn query_config(args: &[String]) -> Result<QueryConfig, String> {
    let evaluator =
        std::env::current_exe().map_err(|error| format!("current executable: {error}"))?;
    let mut config = QueryConfig::new(evaluator);
    if let Some(seconds) = flag(args, "--q-timeout") {
        let seconds: u64 = seconds
            .parse()
            .map_err(|error| format!("--q-timeout: {error}"))?;
        config.timeout = Duration::from_secs(seconds);
    }
    Ok(config)
}

async fn serve(args: &[String]) -> Result<(), String> {
    let mode = auth_mode(args)?;
    let listen: SocketAddr = flag(args, "--listen")
        .unwrap_or_else(|| DEFAULT_LISTEN.to_string())
        .parse()
        .map_err(|error| format!("--listen: {error}"))?;
    let settings = Settings {
        mode,
        public_url: flag(args, "--public-url").unwrap_or_else(|| format!("http://{listen}")),
        client_address_header: flag(args, "--client-address-header"),
        query: query_config(args)?,
    };
    let quota = bytes(args, "--project-quota-bytes")?;
    let transport = transport(args)?;
    let store = object_store(&transport)?;
    let db = if args.iter().any(|arg| arg == "--no-migrate") {
        let db = Db::connect_migrated(&env("SYNC_CAS_DATABASE_URL")?, &transport)?;
        db.check_migrated().await?;
        db
    } else {
        database(&transport).await?
    };
    let mut app = App::new(db, store, settings);
    if let Some(quota) = quota {
        app.project_quota_bytes = quota;
    }
    app.ready_for_endings()
        .await
        .map_err(|error| format!("connections of endings: {error}"))?;
    let app = Arc::new(app);
    let listener = Listener::bind(listen).map_err(|error| format!("bind {listen}: {error}"))?;
    eprintln!("napl-sync-api listening on {listen} (auth {mode:?})");
    let service = router(app).into_make_service_with_connect_info::<Peer>();
    axum::serve(listener, service)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .map_err(|error| format!("serve: {error}"))
}

async fn provision(args: &[String]) -> Result<(), String> {
    let project = required(args, "--project")?;
    let org = required(args, "--org")?;
    let owner = flag(args, "--owner");
    let public_url = flag(args, "--public-url");
    if public_url.is_some() && owner.is_none() {
        return Err("--public-url invites the owner: name one with --owner".to_string());
    }
    let transport = transport(args)?;
    let db = operators_database(&transport).await?;
    match (owner, public_url) {
        (Some(owner), Some(public_url)) => {
            let (token, link) = maintenance::provision_inviting(&db, &org, &project, &owner)
                .await
                .map_err(|error| error.detail)?;
            println!("{token}\n{}", invitation::url(&public_url, &link));
        }
        (owner, _) => {
            let token = maintenance::provision(&db, &org, &project, owner.as_deref())
                .await
                .map_err(|error| error.detail)?;
            println!("{token}");
        }
    }
    Ok(())
}

async fn switch(args: &[String], switch: Switch) -> Result<(), String> {
    let all = args.iter().any(|arg| arg == "--all");
    let project = flag(args, "--project");
    if all == project.is_some() {
        return Err("name one project with --project, or every project with --all".to_string());
    }
    let transport = transport(args)?;
    let db = operators_database(&transport).await?;
    let changed = maintenance::switch(&db, switch, project.as_deref())
        .await
        .map_err(|error| error.detail)?;
    println!("{changed} projects changed");
    Ok(())
}

async fn quota(args: &[String]) -> Result<(), String> {
    let project = required(args, "--project")?;
    let limit = bytes(args, "--bytes")?.ok_or("--bytes is required")?;
    let transport = transport(args)?;
    let db = operators_database(&transport).await?;
    let used = maintenance::set_quota(&db, &project, limit)
        .await
        .map_err(|error| error.detail)?;
    println!("{project} holds {used} of {limit} bytes");
    Ok(())
}

async fn approve(args: &[String]) -> Result<(), String> {
    let code = args
        .first()
        .filter(|arg| !arg.starts_with("--"))
        .ok_or("a user code is required")?;
    let principal = required(args, "--principal")?;
    let transport = transport(args)?;
    let db = operators_database(&transport).await?;
    device::approve_operator(&db, code, &principal)
        .await
        .map_err(|error| error.detail)?;
    println!("approved");
    Ok(())
}

async fn erase(args: &[String]) -> Result<(), String> {
    let principal = required(args, "--principal")?;
    let transport = transport(args)?;
    let db = operators_database(&transport).await?;
    let erased = erasure::erase(&db, &principal)
        .await
        .map_err(|error| error.detail)?;
    println!(
        "erased to {} in {} projects",
        erased.tombstone, erased.projects
    );
    Ok(())
}

async fn gc(args: &[String]) -> Result<(), String> {
    let grace = match flag(args, "--older-than-days") {
        Some(days) => days
            .parse()
            .map_err(|error| format!("--older-than-days: {error}"))?,
        None => collect::DEFAULT_GRACE_DAYS,
    };
    let transport = transport(args)?;
    let store = object_store(&transport)?;
    let db = operators_database(&transport).await?;
    let done = collect::gc(&db, &store, grace)
        .await
        .map_err(|error| error.detail)?;
    println!(
        "unreachable {} deleted {} expired {} orphaned {}",
        done.unreachable, done.deleted, done.expired, done.orphaned
    );
    Ok(())
}

/// The flags a command takes: those that take a value, then those that do not.
type Flags = (&'static [&'static str], &'static [&'static str]);

fn flags_of(command: &str) -> Option<Flags> {
    Some(match command {
        "serve" => (
            &[
                "--listen",
                "--auth",
                "--public-url",
                "--client-address-header",
                "--q-timeout",
                "--project-quota-bytes",
            ],
            &["--no-migrate"],
        ),
        "migrate" => (&[], &[]),
        "provision" => (&["--project", "--org", "--owner", "--public-url"], &[]),
        "freeze" | "thaw" | "suspend" | "resume" => (&["--project"], &["--all"]),
        "quota" => (&["--project", "--bytes"], &[]),
        "approve" | "erase" => (&["--principal"], &[]),
        "gc" => (&["--older-than-days"], &[]),
        _ => return None,
    })
}

fn check(command: &str, args: &[String]) -> Result<(), String> {
    let (valued, switches) =
        flags_of(command).ok_or_else(|| format!("unknown command `{command}`"))?;
    let user_code = command == "approve" && args.first().is_some_and(|arg| !arg.starts_with('-'));
    let mut rest = args.iter().skip(usize::from(user_code));
    while let Some(arg) = rest.next() {
        let arg = arg.as_str();
        if valued.contains(&arg) {
            if rest.next().is_none_or(|value| value.starts_with("--")) {
                return Err(format!("{arg} takes a value"));
            }
        } else if arg != "--allow-plaintext" && !switches.contains(&arg) {
            return Err(format!("unknown argument `{arg}`"));
        }
    }
    Ok(())
}

async fn run(args: Vec<String>) -> Result<(), String> {
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!("{USAGE}");
        return Ok(());
    }
    let (command, rest) = match args.split_first() {
        Some((first, rest)) if !first.starts_with('-') => (first.as_str(), rest),
        _ => ("serve", args.as_slice()),
    };
    check(command, rest)?;
    match command {
        "migrate" => {
            database(&transport(rest)?).await?;
            println!("migrated");
            Ok(())
        }
        "provision" => provision(rest).await,
        "approve" => approve(rest).await,
        "freeze" => switch(rest, Switch::Freeze).await,
        "thaw" => switch(rest, Switch::Thaw).await,
        "suspend" => switch(rest, Switch::Suspend).await,
        "resume" => switch(rest, Switch::Resume).await,
        "quota" => quota(rest).await,
        "erase" => erase(rest).await,
        "gc" => gc(rest).await,
        _ => serve(rest).await,
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let child = match args.first().map(String::as_str) {
        Some("evaluate") => Some(run_evaluator(&args[1..])),
        Some("view") => Some(run_viewer(&args[1..])),
        _ => None,
    };
    if let Some(code) = child {
        return ExitCode::from(u8::try_from(code).unwrap_or(1));
    }
    let outcome = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("runtime: {error}"))
        .and_then(|runtime| runtime.block_on(run(args)));
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}\n{USAGE}");
            ExitCode::from(2)
        }
    }
}
