#![cfg(feature = "it")]

mod common;

use common::service::*;
use napl_store::store_hash::ObjectKind;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use serde_json::json;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

#[test]
fn grants_end_with_the_member_who_minted_them_and_their_own_sign_in_then_opens_nothing() {
    let service = Service::start();
    service.provision("org-1", "p-a", ALICE);
    service.provision("org-1", "p-b", ALICE);
    let alice = service.token(ALICE);
    let member = |project: &str, who: &str, role: &str| {
        service
            .put_json(
                &format!("/v1/p/{project}/members/{who}"),
                &alice,
                json!({"role": role}),
            )
            .expect(200);
    };
    let remove = |project: &str, who: &str| {
        service
            .send(
                "DELETE",
                &format!("/v1/p/{project}/members/{who}"),
                Some(&alice),
                None,
            )
            .expect(204);
    };
    let grant = |token: &str, role: &str| {
        service
            .post("/v1/p/p-a/tokens", Some(token), json!({ "role": role }))
            .expect(200)
            .json()["token"]
            .as_str()
            .expect("a grant")
            .to_string()
    };
    member("p-a", BOB, "owner");
    member("p-b", BOB, "contributor");
    let session = service.sign_in(BOB);
    let bob = session["accessToken"].as_str().expect("access").to_string();
    let refresh = session["refreshToken"].as_str().expect("refresh");
    let minted = grant(&bob, "owner");
    let second = grant(&minted, "ci");
    let kept = grant(&alice, "ci");
    for token in [&minted, &second, &kept] {
        service.get("/v1/p/p-a/refs", Some(token)).expect(200);
    }

    remove("p-a", BOB);
    for token in [&minted, &second] {
        service
            .get("/v1/p/p-a/refs", Some(token))
            .refused(401, "unauthenticated");
    }
    service.get("/v1/p/p-a/refs", Some(&kept)).expect(200);
    service
        .get("/v1/p/p-a/refs", Some(&bob))
        .refused(404, "project-absent");
    service.get("/v1/p/p-b/refs", Some(&bob)).expect(200);

    remove("p-b", BOB);
    service
        .get("/v1/p/p-b/refs", Some(&bob))
        .refused(404, "project-absent");
    let next = service
        .post("/v1/auth/refresh", None, json!({"refreshToken": refresh}))
        .expect(200)
        .json();
    let me = service.get("/v1/auth/me", next["accessToken"].as_str());
    assert_eq!(me.expect(200).json()["projects"], json!([]));

    member("p-a", CAROL, "owner");
    let demoted = grant(&service.token(CAROL), "owner");
    member("p-a", CAROL, "contributor");
    service
        .get("/v1/p/p-a/refs", Some(&demoted))
        .refused(401, "unauthenticated");
}

#[test]
fn a_flood_of_device_codes_from_one_address_is_slowed_down() {
    let service = Service::start();
    let start = || service.post("/v1/auth/device", None, json!({"client": "napl-sync"}));
    for _ in 0..20 {
        start().expect(200);
    }
    start().refused(429, "slow-down");
    let live = service.admin_rows("select count(*) from device_codes");
    assert_eq!(live[0].get::<_, i64>(0), 20);
    service.admin_rows("update device_codes set expires_at = now() returning 1");
    start().expect(200);
}

#[test]
fn an_upload_that_holds_a_secret_or_a_withheld_kind_is_refused_and_not_stored() {
    let service = Service::start();
    service.provision("org-1", "p-a", ALICE);
    let alice = service.token(ALICE);
    let key = format!(
        "# Greet\n-----BEGIN {0} KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASC\n-----END {0} KEY-----\n",
        "PRIVATE"
    );
    let bare = blob(&key);
    let framed = frame(
        ObjectKind::Proposal,
        &json!({"v": 1, "base": null, "module": "m", "rationale": key}),
    );
    for object in [&bare, &framed] {
        let refused = service
            .put_object("p-a", &alice, object)
            .refused(422, "secret-detected");
        assert!(!refused.to_string().contains("MIIEvQ"), "{refused}");
        assert_eq!(refused["rules"][0].as_str().map(str::is_empty), Some(false));
        service
            .get(&format!("/v1/p/p-a/objects/{}", object.0), Some(&alice))
            .refused(404, "object-absent");
    }
    let surface = frame(ObjectKind::Surface, &json!({"items": []}));
    let refused = service
        .put_object("p-a", &alice, &surface)
        .refused(422, "kind-not-syncable");
    assert_eq!(refused["kind"], "surface");
    assert!(!service.logs().contains("MIIEvQ"));
}

fn openssl(dir: &Path, args: &[&str]) {
    let output = Command::new("openssl")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("openssl runs");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn certificates(dir: &Path) {
    let subject = ["-subj", "/CN=napl test", "-days", "2", "-nodes"];
    let mut root = vec!["req", "-x509", "-newkey", "rsa:2048"];
    root.extend(["-keyout", "root.key", "-out", "root.pem"]);
    root.extend(subject);
    openssl(dir, &root);
    openssl(
        dir,
        &[
            "req",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-subj",
            "/CN=localhost",
            "-keyout",
            "leaf.key",
            "-out",
            "leaf.csr",
        ],
    );
    write(
        &dir.join("leaf.ext"),
        "subjectAltName=DNS:localhost\nbasicConstraints=CA:FALSE\n",
    );
    openssl(
        dir,
        &[
            "x509",
            "-req",
            "-in",
            "leaf.csr",
            "-CA",
            "root.pem",
            "-CAkey",
            "root.key",
            "-CAcreateserial",
            "-days",
            "2",
            "-extfile",
            "leaf.ext",
            "-out",
            "leaf.pem",
        ],
    );
}

fn tls_front(service: &Service, dir: &Path, upstream: &str, postgres: bool) -> u16 {
    let chain: Vec<CertificateDer<'static>> =
        vec![CertificateDer::from_pem_file(dir.join("leaf.pem")).expect("leaf")];
    let key = PrivateKeyDer::from_pem_file(dir.join("leaf.key")).expect("key");
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("versions")
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .expect("server config");
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let upstream = upstream.to_string();
    service.runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("address").port();
        tokio::spawn(async move {
            while let Ok((mut client, _)) = listener.accept().await {
                let (acceptor, upstream) = (acceptor.clone(), upstream.clone());
                tokio::spawn(async move {
                    if postgres {
                        let mut request = [0u8; 8];
                        client.read_exact(&mut request).await.ok()?;
                        client.write_all(b"S").await.ok()?;
                    }
                    let mut secured = acceptor.accept(client).await.ok()?;
                    let mut plain = tokio::net::TcpStream::connect(upstream).await.ok()?;
                    tokio::io::copy_bidirectional(&mut secured, &mut plain)
                        .await
                        .ok()
                });
            }
        });
        port
    })
}

#[test]
fn postgres_and_the_bucket_are_reached_over_verified_tls_and_never_in_clear_off_loopback() {
    let service = Service::start();
    let scratch = Scratch::new("tls");
    certificates(&scratch.0);
    let database = tls_front(&service, &scratch.0, &service.infra.pg, true);
    let bucket = tls_front(&service, &scratch.0, &service.infra.s3, false);
    let run = |trusted: bool, database_host: &str, bucket: &str| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_napl-sync-api"));
        command.args(["gc"]);
        environment(&service.infra, &mut command);
        let at = |tail: &str, query: &str| {
            format!("postgres://{tail}@{database_host}/{}{query}", common::PG_DB)
        };
        let query = if database_host.starts_with("localhost") {
            "?sslmode=require"
        } else {
            ""
        };
        command
            .env("SYNC_CAS_DATABASE_URL", at(common::SERVICE_URL_TAIL, query))
            .env(
                "SYNC_CAS_ADMIN_DATABASE_URL",
                at(common::PG_URL_TAIL, query),
            )
            .env("SYNC_CAS_S3_ENDPOINT", bucket);
        if trusted {
            command.env("SYNC_CAS_CA_FILE", scratch.0.join("root.pem"));
        }
        command
    };
    let secured = format!("localhost:{database}");
    let output = run(true, &secured, &format!("https://localhost:{bucket}"))
        .output()
        .expect("runs");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let refused = run(true, &secured, "http://bucket.example.org")
        .output()
        .expect("runs");
    let said = String::from_utf8_lossy(&refused.stderr).into_owned();
    assert!(
        refused.status.code() == Some(2) && said.contains("--allow-plaintext"),
        "{said}"
    );

    let store = |trusted: bool| {
        let roots = std::fs::read(scratch.0.join("root.pem")).expect("root");
        let transport = napl_sync_api::transport::Transport::new(false, trusted.then_some(&roots))
            .expect("transport");
        let config = napl_sync_api::s3::S3Config {
            endpoint: format!("https://localhost:{bucket}"),
            ..service.infra.s3_config()
        };
        let bucket = napl_sync_api::s3::ObjectStore::new(&config, &transport).expect("a store");
        let url = format!(
            "postgres://{}@{secured}/{}?sslmode=require",
            common::SERVICE_URL_TAIL,
            common::PG_DB
        );
        let database =
            napl_sync_api::db::Db::connect_migrated(&url, &transport).expect("a database");
        service.runtime.block_on(async {
            let put = bucket.put_if_absent("tls", "probe", b"x".to_vec()).await;
            (put.is_ok(), database.ping().await.is_ok())
        })
    };
    assert_eq!(store(true), (true, true));
    assert_eq!(
        store(false),
        (false, false),
        "an unknown authority is refused"
    );
}
