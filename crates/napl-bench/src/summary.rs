use serde_json::{Map, Value};
use std::process::ExitCode;

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Pass,
    Fail,
    CannotDecide,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Status::Pass => "pass",
            Status::Fail => "fail",
            Status::CannotDecide => "cannot-decide",
        }
    }

    pub fn exit_code(self) -> u8 {
        match self {
            Status::Pass => 0,
            Status::Fail => 1,
            Status::CannotDecide => 3,
        }
    }
}

#[derive(Debug, Default)]
pub struct Sut {
    pub bin: Option<String>,
    pub rev: Option<String>,
}

#[derive(Debug)]
pub struct Summary {
    pub rig: String,
    pub status: Status,
    pub reason: Option<String>,
    pub metrics: Map<String, Value>,
    pub thresholds: Map<String, Value>,
    pub sut: Sut,
    pub seed: Option<u64>,
}

impl Summary {
    pub fn cannot_decide(rig: &str, reason: &str) -> Summary {
        Summary {
            rig: rig.to_string(),
            status: Status::CannotDecide,
            reason: Some(reason.to_string()),
            metrics: Map::new(),
            thresholds: Map::new(),
            sut: Sut::default(),
            seed: None,
        }
    }

    pub fn to_line(&self) -> String {
        format!(
            "{{\"v\":1,\"rig\":{},\"status\":{},\"reason\":{},\"metrics\":{},\"thresholds\":{},\"sut\":{{\"bin\":{},\"rev\":{}}},\"seed\":{}}}",
            Value::from(self.rig.as_str()),
            Value::from(self.status.label()),
            Value::from(self.reason.as_deref()),
            Value::Object(self.metrics.clone()),
            Value::Object(self.thresholds.clone()),
            Value::from(self.sut.bin.as_deref()),
            Value::from(self.sut.rev.as_deref()),
            Value::from(self.seed),
        )
    }

    pub fn emit(&self) -> ExitCode {
        println!("{}", self.to_line());
        ExitCode::from(self.status.exit_code())
    }
}

pub fn usage_error(message: &str) -> ExitCode {
    eprintln!("napl-bench: {message}");
    eprintln!(
        "usage: napl-bench <store|history|hook|redaction|drift|mcp|telemetry-schema> [arguments]"
    );
    ExitCode::from(2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn stub_line() -> String {
        Summary::cannot_decide("V-12", "not-built").to_line()
    }

    #[test]
    fn the_stub_line_is_the_documented_z2_line() {
        assert_eq!(
            stub_line(),
            r#"{"v":1,"rig":"V-12","status":"cannot-decide","reason":"not-built","metrics":{},"thresholds":{},"sut":{"bin":null,"rev":null},"seed":null}"#
        );
    }

    #[test]
    fn the_line_parses_back_to_the_fields_it_was_built_from() {
        let mut metrics = Map::new();
        metrics.insert("commit_p95_ms".to_string(), json!(41.5));
        let mut thresholds = Map::new();
        thresholds.insert("commit_p95_ms".to_string(), json!(200));
        let summary = Summary {
            rig: "V-12".to_string(),
            status: Status::Pass,
            reason: None,
            metrics,
            thresholds,
            sut: Sut {
                bin: Some("/work/napl".to_string()),
                rev: Some("4cda05c".to_string()),
            },
            seed: Some(7),
        };
        let parsed: Value = serde_json::from_str(&summary.to_line()).unwrap();
        assert_eq!(
            parsed,
            json!({
                "v": 1,
                "rig": "V-12",
                "status": "pass",
                "reason": null,
                "metrics": {"commit_p95_ms": 41.5},
                "thresholds": {"commit_p95_ms": 200},
                "sut": {"bin": "/work/napl", "rev": "4cda05c"},
                "seed": 7,
            })
        );
    }

    #[test]
    fn each_status_has_its_exit_code() {
        assert_eq!(Status::Pass.exit_code(), 0);
        assert_eq!(Status::Fail.exit_code(), 1);
        assert_eq!(Status::CannotDecide.exit_code(), 3);
    }

    #[test]
    fn a_reason_with_line_breaks_stays_on_one_line() {
        let line = Summary::cannot_decide("V-18", "first\nsecond\r\nthird").to_line();
        assert!(!line.contains('\n'));
        assert!(!line.contains('\r'));
        let parsed: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed["reason"], json!("first\nsecond\r\nthird"));
    }
}
