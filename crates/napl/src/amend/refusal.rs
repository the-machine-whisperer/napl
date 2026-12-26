use serde_json::{json, Value};

pub const REFUSAL_CODES: [&str; 9] = [
    "usage",
    "reference-unresolvable",
    "sentence-not-found",
    "op-not-applicable",
    "anchor-collision",
    "attribution-out-of-cover",
    "prompt-invalid",
    "io-error",
    "unsupported-version",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub code: &'static str,
    pub location: String,
    pub hint: String,
}

impl Refusal {
    pub fn new(code: &'static str, location: impl Into<String>, hint: impl Into<String>) -> Self {
        Refusal {
            code,
            location: location.into(),
            hint: hint.into(),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({"code": self.code, "where": self.location, "hint": self.hint})
    }
}

pub fn usage(location: impl Into<String>, hint: impl Into<String>) -> Refusal {
    Refusal::new("usage", location, hint)
}
