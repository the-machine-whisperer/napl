#![allow(dead_code)]

pub mod machine;
pub mod service;

use napl_sync_api::s3::S3Config;
use napl_sync_api::transport::Transport;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

pub const S3_USER: &str = "napl";
pub const S3_SECRET: &str = "napl-rig-secret";
pub const S3_BUCKET: &str = "napl-objects";
pub const PG_URL_TAIL: &str = "napl:napl-rig";
pub const PG_DB: &str = "napl_sync";
pub const SERVICE_URL_TAIL: &str = "napl_sync_service:svc-password";

static NEXT_INFRA: AtomicUsize = AtomicUsize::new(0);

pub struct Infra {
    compose_project: String,
    pub pg: String,
    pub s3: String,
}

fn compose_file() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts/verify/sync-cas/docker-compose.yml")
}

fn compose(project: &str, args: &[&str]) -> Result<String, String> {
    let output = Command::new("docker")
        .arg("compose")
        .arg("-f")
        .arg(compose_file())
        .arg("-p")
        .arg(project)
        .args(args)
        .env("COMPOSE_PROJECT_NAME", project)
        .output()
        .map_err(|error| format!("docker compose: {error}"))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

impl Infra {
    pub fn up() -> Result<Infra, String> {
        let compose_project = format!(
            "napl-sync-api-it-{}-{}",
            std::process::id(),
            NEXT_INFRA.fetch_add(1, Ordering::SeqCst)
        );
        let mut infra = Infra {
            compose_project,
            pg: String::new(),
            s3: String::new(),
        };
        compose(&infra.compose_project, &["up", "--wait"])?;
        infra.pg = compose(&infra.compose_project, &["port", "postgres", "5432"])?;
        infra.s3 = compose(&infra.compose_project, &["port", "minio", "9000"])?;
        Ok(infra)
    }

    pub fn admin_url(&self) -> String {
        format!("postgres://{PG_URL_TAIL}@{}/{PG_DB}", self.pg)
    }

    pub fn service_url(&self) -> String {
        self.service_url_at(&self.pg)
    }

    pub fn service_url_at(&self, address: &str) -> String {
        format!("postgres://{SERVICE_URL_TAIL}@{address}/{PG_DB}")
    }

    pub fn s3_config(&self) -> S3Config {
        S3Config {
            endpoint: format!("http://{}", self.s3),
            bucket: S3_BUCKET.to_string(),
            access_key: S3_USER.to_string(),
            secret_key: S3_SECRET.to_string(),
        }
    }
}

impl Drop for Infra {
    fn drop(&mut self) {
        let _ = compose(&self.compose_project, &["down", "-v"]);
    }
}

pub fn plain() -> Transport {
    Transport::new(false, None).expect("transport")
}
