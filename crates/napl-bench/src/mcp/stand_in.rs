use super::client::LEGACY;
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use std::process::ExitCode;
use std::thread;
use std::time::Duration;

fn answer(request: &Value, delay: Duration) -> Value {
    if request["method"] != "tools/call" {
        return json!({"protocolVersion": LEGACY});
    }
    thread::sleep(delay);
    let structured = match request["params"]["name"].as_str() {
        Some("napl_state") => json!({"modules": [{"sections": [{"anchor": "stand-in"}]}]}),
        Some("napl_propose") => json!({"outcome": "proposed"}),
        _ => json!({"findings": []}),
    };
    json!({"structuredContent": structured, "isError": false})
}

pub fn serve(args: &[String]) -> ExitCode {
    let delay = args.first().and_then(|millis| millis.parse().ok());
    let delay = Duration::from_millis(delay.unwrap_or(0));
    let mut out = io::stdout().lock();
    for line in io::stdin().lock().lines().map_while(Result::ok) {
        let Ok(request) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if request.get("id").is_none() {
            continue;
        }
        let reply =
            json!({"jsonrpc": "2.0", "id": request["id"], "result": answer(&request, delay)});
        if writeln!(out, "{reply}").and_then(|()| out.flush()).is_err() {
            break;
        }
    }
    ExitCode::SUCCESS
}
