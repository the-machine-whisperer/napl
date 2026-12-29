//! What one `napl mcp` process keeps between calls never stands in for the
//! workspace or the store: after each change the counts of `napl_state` are the
//! ones a fresh `napl drift` reports.

mod common;

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use common::{data_home, scratch, write, Scratch};
use napl::store_view::verify_envelope;
use napl_store::store_hash::verify_object;
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};

const CODE: &str = "\"\"\"Refund rules.\"\"\"\n\nLIMIT = 50\n\n\ndef refund(order, amount):\n    if amount > order.total:\n        raise ValueError(\"too much\")\n    order.balance -= amount\n    return order\n\n\ndef receipt(order):\n    return f\"refunded {order.id}\"\n";

const SPEC: &str = "---\nmodule: refunds\nkind: anchored\ncovers: [\"app/**\"]\n---\n# Refunds\n\nA refund above the order total is refused.\n\nA refund lowers the balance.\n\nA receipt names the order.\n";

const RULES: &str =
    "---\nmodule: rules\nkind: spec\n---\n# Money {#money}\n\nAmounts are whole cents.\n";

const BILLING: &str = "---\nmodule: billing\ndeps: []\nroots: [billing]\ntargets: [rust]\n---\n# Totals\n\nThe total of a cart is the sum of its item prices.\n";

const BILLING_CODE: &str = "pub fn total(prices: &[u32]) -> u32 {\n    prices.iter().sum()\n}\n\npub fn highest(prices: &[u32]) -> u32 {\n    prices.iter().copied().sum()\n}\n";

fn run(ws: &Path, args: &[&str]) -> (bool, Value) {
    let output = Command::new(env!("CARGO_BIN_EXE_napl"))
        .args(args)
        .current_dir(ws)
        .env("XDG_DATA_HOME", data_home())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let answer = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
    (output.status.success(), answer)
}

fn ok(ws: &Path, args: &[&str]) -> Value {
    let (done, answer) = run(ws, args);
    assert!(done, "napl {args:?} failed: {answer}");
    answer
}

struct Server {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
    next: u64,
}

impl Server {
    fn start(ws: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_napl"))
            .args(["mcp", "--workspace", ws.to_str().unwrap()])
            .current_dir(ws)
            .env("XDG_DATA_HOME", data_home())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let input = child.stdin.take();
        let output = BufReader::new(child.stdout.take().unwrap());
        let mut server = Server {
            child,
            input,
            output,
            next: 0,
        };
        server.request("initialize", json!({"capabilities": {}}));
        server
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let message =
            json!({"jsonrpc": "2.0", "id": self.next, "method": method, "params": params});
        let input = self.input.as_mut().unwrap();
        writeln!(input, "{message}").unwrap();
        input.flush().unwrap();
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|err| panic!("{err}: {line:?}"))
    }

    fn state(&mut self, depth: &str) -> Value {
        let reply = self.request(
            "tools/call",
            json!({"name": "napl_state", "arguments": {"depth": depth}}),
        );
        assert_eq!(reply["result"]["isError"], false, "{reply}");
        reply["result"]["structuredContent"].clone()
    }

    fn drift(&mut self) -> Value {
        self.state("digest")["drift"].clone()
    }

    fn close(mut self) {
        drop(self.input.take());
        assert!(self.child.wait().unwrap().success());
    }
}

fn reported(ws: &Path) -> Option<(u64, u64)> {
    let (done, answer) = run(ws, &["drift"]);
    done.then(|| {
        let findings = answer["findings"].as_array().unwrap();
        let level = |wanted: &str| {
            findings
                .iter()
                .filter(|finding| finding["level"] == wanted)
                .count() as u64
        };
        (level("d0"), level("d1"))
    })
}

fn agreed(server: &mut Server, ws: &Path, after: &str) -> Option<(u64, u64)> {
    let counts = reported(ws);
    let shown = server.drift();
    assert_eq!(shown["d0"], json!(counts.map(|(d0, _)| d0)), "d0 {after}");
    assert_eq!(shown["d1"], json!(counts.map(|(_, d1)| d1)), "d1 {after}");
    counts
}

fn swap_unseen(path: &Path, from: &str, to: &str) {
    assert_eq!(from.len(), to.len());
    let text = std::fs::read_to_string(path).unwrap();
    assert!(text.contains(from), "{text}");
    let modified = std::fs::metadata(path).unwrap().modified().unwrap();
    std::fs::write(path, text.replacen(from, to, 1)).unwrap();
    let file = std::fs::File::options().write(true).open(path).unwrap();
    file.set_modified(modified).unwrap();
}

fn repository() -> (Scratch, PathBuf) {
    let scratch = scratch("state-cost");
    let ws = scratch.root.join("ws");
    write(&ws.join("app/refunds.py"), CODE);
    ok_in_new(&ws);
    write(&ws.join("requirements/refunds.napl"), SPEC);
    let claims = scratch.root.join("claims.json");
    write(
        &claims,
        &json!([
            {"sentence": {"promptLines": [8, 8]}, "path": "app/refunds.py", "lines": [7, 8]},
            {"sentence": {"promptLines": [10, 10]}, "path": "app/refunds.py", "lines": [9, 9]},
            {"sentence": {"promptLines": [12, 12]}, "path": "app/refunds.py", "lines": [13, 14]},
        ])
        .to_string(),
    );
    let claims = claims.to_str().unwrap();
    ok(
        &ws,
        &["add", "--module", "refunds", "--attribution", claims],
    );
    ok(&ws, &["commit"]);
    write(&ws.join("requirements/rules.napl"), RULES);
    ok(&ws, &["add", "requirements/rules.napl"]);
    ok(&ws, &["commit"]);
    write(&ws.join("billing/billing.napl"), BILLING);
    write(
        &ws.join("billing/Cargo.toml"),
        "[package]\nname = \"billing\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(&ws.join("billing/src/billing.rs"), BILLING_CODE);
    let map = scratch.root.join("billing.yaml");
    write(
        &map,
        "module: \"billing\"\ntarget: \"rust\"\nstale: false\nentries:\n  - promptLines: [1, 3]\n    file: \"billing/src/billing.rs\"\n    lines: [1, 3]\n    note: \"Totals\"\n",
    );
    let map = map.to_str().unwrap();
    ok(&ws, &["add", "--module", "billing", "--attribution", map]);
    ok(&ws, &["commit"]);
    (scratch, ws)
}

fn ok_in_new(ws: &Path) {
    ok(ws, &["init"]);
}

fn head(ws: &Path) -> String {
    std::fs::read_to_string(ws.join(".napl/store/HEAD")).unwrap()
}

fn an_event(objects: &Path) -> Option<(PathBuf, usize)> {
    for entry in std::fs::read_dir(objects).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            if let Some(found) = an_event(&path) {
                return Some(found);
            }
            continue;
        }
        let bytes = std::fs::read(&path).unwrap();
        let magic = b"napl-store event v1 ";
        let Some(at) = bytes
            .windows(magic.len())
            .position(|window| window == magic)
        else {
            continue;
        };
        let header = bytes[at..].iter().position(|byte| *byte == b'\n').unwrap();
        return Some((path, at + header + 1));
    }
    None
}

#[test]
fn counts_follow_every_change_within_one_server_process() {
    let (_scratch, ws) = repository();
    let mut server = Server::start(&ws);
    let landed = agreed(&mut server, &ws, "at the start");
    assert_eq!(agreed(&mut server, &ws, "unchanged"), landed);

    let code = ws.join("app/refunds.py");
    write(
        &code,
        &format!("{CODE}\n\ndef too_old(order):\n    return order.age > 30\n"),
    );
    assert_ne!(agreed(&mut server, &ws, "after an edit"), landed);
    write(&code, CODE);
    assert_eq!(agreed(&mut server, &ws, "after the edit is undone"), landed);

    swap_unseen(&code, "LIMIT = 50", "LIMIT = 51");
    assert_ne!(
        agreed(&mut server, &ws, "after a covered edit of one length"),
        landed
    );
    swap_unseen(&code, "LIMIT = 51", "LIMIT = 50");
    assert_eq!(agreed(&mut server, &ws, "after it is undone"), landed);
    let owned = ws.join("billing/src/billing.rs");
    swap_unseen(&owned, "copied().sum()", "copied().max()");
    assert_ne!(
        agreed(&mut server, &ws, "after an owned edit of one length"),
        landed
    );
    swap_unseen(&owned, "copied().max()", "copied().sum()");
    assert_eq!(agreed(&mut server, &ws, "after that is undone"), landed);

    write(&ws.join("app/extra.py"), "def extra():\n    return 1\n");
    assert_ne!(agreed(&mut server, &ws, "after a new covered file"), landed);
    std::fs::remove_file(ws.join("app/extra.py")).unwrap();
    assert_eq!(agreed(&mut server, &ws, "after it is removed"), landed);
    std::fs::remove_file(&code).unwrap();
    assert_ne!(
        agreed(&mut server, &ws, "after a covered file is removed"),
        landed
    );
    write(&code, CODE);

    let prompt = ws.join("requirements/refunds.napl");
    write(&prompt, &format!("{SPEC}\nA refund is written down.\n"));
    assert_ne!(agreed(&mut server, &ws, "after an edited prompt"), landed);
    write(&prompt, SPEC);
    agreed(&mut server, &ws, "after the prompt is put back");

    let shown = server.state("full")["modules"].clone();
    swap_unseen(&prompt, "lowers", "raises");
    let edited = server.state("full")["modules"].clone();
    assert_ne!(edited, shown);
    let mut fresh = Server::start(&ws);
    assert_eq!(edited, fresh.state("full")["modules"]);
    fresh.close();
    swap_unseen(&prompt, "raises", "lowers");
    assert_eq!(server.state("full")["modules"], shown);

    let declaring = BILLING.replace(
        "targets: [rust]\n",
        "targets: [rust]\nsatisfies: [rules#money]\n",
    );
    write(&ws.join("billing/billing.napl"), &declaring);
    assert_eq!(
        agreed(&mut server, &ws, "after a prompt declares a section"),
        landed
    );
    write(&ws.join("billing/billing.napl"), BILLING);

    let before = head(&ws);
    swap_unseen(&owned, "copied().sum()", "copied().max()");
    let edited = agreed(&mut server, &ws, "before the landing");
    ok(&ws, &["add", "--module", "billing"]);
    ok(&ws, &["commit"]);
    let after = head(&ws);
    assert_ne!(before, after);
    let transition = agreed(&mut server, &ws, "after a new transition");
    assert_ne!(transition, edited);
    assert_ne!(transition, landed);

    write(&ws.join(".napl/store/HEAD"), &before);
    assert_eq!(agreed(&mut server, &ws, "after HEAD goes back"), edited);
    write(&ws.join(".napl/store/HEAD"), &after);
    assert_eq!(agreed(&mut server, &ws, "after HEAD returns"), transition);

    let (file, at) = an_event(&ws.join(".napl/store/objects")).unwrap();
    let sound = std::fs::read(&file).unwrap();
    let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
    let mut damaged = sound.clone();
    damaged[at] ^= 1;
    let mut permissions = std::fs::metadata(&file).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    std::fs::set_permissions(&file, permissions).unwrap();
    std::fs::write(&file, &damaged).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    assert_eq!(agreed(&mut server, &ws, "over a damaged object"), None);
    std::fs::write(&file, &sound).unwrap();
    assert_eq!(
        agreed(&mut server, &ws, "over the repaired object"),
        transition
    );
    server.close();
}

fn envelope(header: &str, payload: &[u8]) -> Vec<u8> {
    [header.as_bytes(), b"\n", payload].concat()
}

fn name_of(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[test]
fn an_envelope_verifies_exactly_where_the_store_says_it_does() {
    let json = |kind: &str, payload: &str| {
        envelope(
            &format!("napl-store {kind} v1 {}", payload.len()),
            payload.as_bytes(),
        )
    };
    let cases = vec![
        json("blob", "anything at all"),
        json("event", "{\"a\":1,\"b\":[true,null,\"é\\n\"],\"c\":{}}\n"),
        json("event", "{\"a\":1.5,\"b\":-3}\n"),
        json("event", "{\"b\":1,\"a\":2}\n"),
        json("event", "{\"a\":1,\"a\":1}\n"),
        json("event", "{\"a\": 1}\n"),
        json("event", "{\"a\":\"\\u0041\"}\n"),
        json("event", "{\"a\":1e2}\n"),
        json("event", "{\"a\":1}"),
        json("event", "not json\n"),
        json("nothing", "x"),
        envelope("napl-store blob v1 9", b"x"),
        envelope("napl-store blob v1 01", b"x"),
        envelope("napl-store blob v01 1", b"x"),
        envelope("napl-store blob v2 1", b"x"),
        envelope("napl-store blob v1 1 more", b"x"),
        envelope("napl-other blob v1 1", b"x"),
        envelope("napl-store blob 1", b"x"),
        b"napl-store blob v1 1".to_vec(),
        envelope("napl-store blob v1 1", b"\xff"),
    ];
    let mut passed = 0;
    for bytes in &cases {
        for name in [name_of(bytes), name_of(b"another")] {
            let ours = verify_envelope(&name, bytes);
            match verify_object(&name, bytes) {
                Ok(theirs) => {
                    passed += 1;
                    let ours = ours.unwrap();
                    assert_eq!(ours.kind, theirs.kind);
                    assert_eq!(ours.payload, theirs.payload);
                    if let Some(value) = ours.value {
                        assert_eq!(
                            value,
                            serde_json::from_slice::<Value>(&theirs.payload).unwrap()
                        );
                    }
                }
                Err(why) => {
                    let ours = ours.unwrap_err().detail;
                    assert!(ours.contains(&why.to_string()), "{ours}: {why}");
                }
            }
        }
    }
    assert_eq!(passed, 4);
}
