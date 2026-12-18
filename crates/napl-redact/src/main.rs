use napl_redact::hit::blocks;
use napl_redact::parity::{check, summary};
use napl_redact::scan::{scan, RULES_VERSION};
use napl_redact::wire::{parse_request, rescan_line, response_line, server_hits};
use serde_json::Value;
use std::io::{self, BufRead, BufWriter, Write};
use std::process::ExitCode;

const USAGE: &str =
    "usage: napl-redact rules [--server]\n       napl-redact parity\n       napl-redact version";

fn usage(message: &str) -> ExitCode {
    eprintln!("napl-redact: {message}\n{USAGE}");
    ExitCode::from(2)
}

fn input_lines() -> Result<Vec<String>, String> {
    io::stdin()
        .lock()
        .lines()
        .map(|line| line.map_err(|error| format!("standard input is not readable text: {error}")))
        .filter(|line| line.as_ref().map_or(true, |text| !text.trim().is_empty()))
        .collect()
}

fn answer(line: &str, server: bool) -> Result<String, String> {
    if server {
        let rescan = rescan_line(line)?;
        return Ok(response_line(rescan.id, &rescan.hits));
    }
    let request = parse_request(line)?;
    Ok(response_line(request.id, &scan(&request.text)))
}

fn rules(server: bool) -> ExitCode {
    let lines = match input_lines() {
        Ok(lines) => lines,
        Err(reason) => return usage(&reason),
    };
    let mut out = BufWriter::new(io::stdout().lock());
    for (index, line) in lines.iter().enumerate() {
        match answer(line, server) {
            Ok(response) => {
                if writeln!(out, "{response}").is_err() {
                    return ExitCode::from(2);
                }
            }
            Err(reason) => return usage(&format!("input line {}: {reason}", index + 1)),
        }
    }
    if out.flush().is_err() {
        return ExitCode::from(2);
    }
    ExitCode::SUCCESS
}

fn text_of(line: &str) -> Result<String, String> {
    let value: Value =
        serde_json::from_str(line).map_err(|error| format!("line is not JSON: {error}"))?;
    value
        .get("text")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| "line has no text string".to_string())
}

fn parity() -> ExitCode {
    let lines = match input_lines() {
        Ok(lines) => lines,
        Err(reason) => return usage(&reason),
    };
    let texts: Result<Vec<String>, String> = lines.iter().map(|line| text_of(line)).collect();
    let texts = match texts {
        Ok(texts) => texts,
        Err(reason) => return usage(&reason),
    };
    let report = check(&texts, server_hits);
    println!("{}", summary(&report));
    let blocked = texts.iter().filter(|text| blocks(&scan(text))).count();
    println!("blocked_items={blocked}");
    for index in &report.differing {
        eprintln!(
            "napl-redact: item {index} differs between the client scan and the server rescan"
        );
    }
    match (report.items, report.differing.len()) {
        (0, _) => ExitCode::from(3),
        (_, 0) => ExitCode::SUCCESS,
        _ => ExitCode::from(1),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<&str>>()
        .as_slice()
    {
        ["rules"] => rules(false),
        ["rules", "--server"] => rules(true),
        ["parity"] => parity(),
        ["version"] => {
            println!("{RULES_VERSION}");
            ExitCode::SUCCESS
        }
        _ => usage("unknown command or flag"),
    }
}
