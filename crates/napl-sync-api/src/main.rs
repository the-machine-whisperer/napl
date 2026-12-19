use napl_sync_api::auth::{mint_token, token_hash, Auth, AuthMode};
use napl_sync_api::db::Db;
use napl_sync_api::s3::{ObjectStore, S3Config};
use napl_sync_api::server::{router, App};
use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::Arc;

const USAGE: &str = "usage: napl-sync-api [serve] [--listen <addr>] [--auth open|token]\n       napl-sync-api provision --project <id> --org <org>\n\nEnvironment: SYNC_CAS_DATABASE_URL, SYNC_CAS_S3_ENDPOINT, SYNC_CAS_S3_BUCKET, SYNC_CAS_S3_ACCESS_KEY, SYNC_CAS_S3_SECRET_KEY";
const DEFAULT_LISTEN: &str = "127.0.0.1:8787";

fn env(name: &str) -> Result<String, String> {
    std::env::var(name).map_err(|_| format!("{name} is not set"))
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|arg| arg == name).and_then(|at| args.get(at + 1)).cloned()
}

async fn connect() -> Result<(Db, S3Config), String> {
    let db = Db::connect(&env("SYNC_CAS_DATABASE_URL")?)?;
    db.migrate().await?;
    let s3 = S3Config {
        endpoint: env("SYNC_CAS_S3_ENDPOINT")?,
        bucket: env("SYNC_CAS_S3_BUCKET")?,
        access_key: env("SYNC_CAS_S3_ACCESS_KEY")?,
        secret_key: env("SYNC_CAS_S3_SECRET_KEY")?,
    };
    Ok((db, s3))
}

fn auth_mode(args: &[String]) -> Result<AuthMode, String> {
    match flag(args, "--auth").as_deref() {
        None | Some("token") => Ok(AuthMode::Token),
        Some("open") => Ok(AuthMode::Open),
        Some(other) => Err(format!("--auth takes open or token, not {other}")),
    }
}

async fn serve(args: &[String]) -> Result<(), String> {
    let mode = auth_mode(args)?;
    let listen: SocketAddr = flag(args, "--listen")
        .unwrap_or_else(|| DEFAULT_LISTEN.to_string())
        .parse()
        .map_err(|error| format!("--listen: {error}"))?;
    let (db, s3) = connect().await?;
    let app = Arc::new(App::new(db, ObjectStore::new(&s3)?, Auth::new(mode)));
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .map_err(|error| format!("bind {listen}: {error}"))?;
    eprintln!("napl-sync-api listening on {listen} (auth {mode:?})");
    axum::serve(listener, router(app))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .map_err(|error| format!("serve: {error}"))
}

async fn provision(args: &[String]) -> Result<(), String> {
    let project = flag(args, "--project").ok_or("--project is required")?;
    let org = flag(args, "--org").ok_or("--org is required")?;
    let (db, _) = connect().await?;
    let token = mint_token()?;
    db.provision(&project, &org, &token_hash(&token))
        .await
        .map_err(|error| error.detail)?;
    println!("{token}");
    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let outcome = match args.first().map(String::as_str) {
        Some("provision") => provision(&args[1..]).await,
        Some("--help") | Some("-h") => {
            println!("{USAGE}");
            Ok(())
        }
        Some("serve") => serve(&args[1..]).await,
        _ => serve(&args).await,
    };
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}\n{USAGE}");
            ExitCode::from(2)
        }
    }
}
