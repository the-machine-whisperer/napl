use serde_json::{json, Value};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Range {
    pub file: String,
    pub start: usize,
    pub end: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Anchor {
    Moved(Range),
    Lost,
}

pub fn text(row: &Value, key: &str) -> Result<String, String> {
    row.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("missing string field `{key}`"))
}

pub fn line_number(row: &Value, key: &str) -> Result<usize, String> {
    row.get(key)
        .and_then(Value::as_u64)
        .and_then(|number| usize::try_from(number).ok())
        .filter(|number| *number >= 1)
        .ok_or_else(|| format!("field `{key}` is not a 1-based line number"))
}

pub fn range_of(row: &Value) -> Result<Range, String> {
    let range = Range {
        file: text(row, "file")?,
        start: line_number(row, "start")?,
        end: line_number(row, "end")?,
    };
    if range.start > range.end {
        return Err(format!(
            "range {}:{}-{} ends before it starts",
            range.file, range.start, range.end
        ));
    }
    Ok(range)
}

pub fn anchor_of(row: &Value) -> Result<Anchor, String> {
    if row.get("deleted").and_then(Value::as_bool) == Some(true) {
        return Ok(Anchor::Lost);
    }
    range_of(row).map(Anchor::Moved)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tally {
    pub tp: u64,
    pub fp: u64,
    pub missed: u64,
    pub survivors: u64,
    pub anchored: u64,
}

impl Tally {
    pub fn add(&mut self, truth: &Anchor, answer: &Anchor) {
        match (truth, answer) {
            (Anchor::Moved(expected), Anchor::Moved(found)) => {
                self.survivors += 1;
                self.anchored += 1;
                if expected == found {
                    self.tp += 1;
                } else {
                    self.fp += 1;
                    self.missed += 1;
                }
            }
            (Anchor::Moved(_), Anchor::Lost) => {
                self.survivors += 1;
                self.missed += 1;
            }
            (Anchor::Lost, Anchor::Moved(_)) => {
                self.anchored += 1;
                self.fp += 1;
            }
            (Anchor::Lost, Anchor::Lost) => {}
        }
    }

    pub fn precision(&self) -> Option<f64> {
        rate(self.tp, self.anchored)
    }

    pub fn recall(&self) -> Option<f64> {
        rate(self.tp, self.survivors)
    }

    pub fn to_json(self, claims: u64) -> Value {
        json!({
            "claims": claims,
            "survivors": self.survivors,
            "anchored": self.anchored,
            "tp": self.tp,
            "fp": self.fp,
            "fn": self.missed,
            "precision": self.precision(),
            "recall": self.recall(),
        })
    }
}

pub fn rate(hits: u64, n: u64) -> Option<f64> {
    if n == 0 {
        None
    } else {
        Some(hits as f64 / n as f64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn moved(file: &str, start: usize, end: usize) -> Anchor {
        Anchor::Moved(Range {
            file: file.to_string(),
            start,
            end,
        })
    }

    #[test]
    fn a_tally_separates_right_wrong_and_missing_answers() {
        let mut tally = Tally::default();
        tally.add(&moved("a.rs", 3, 5), &moved("a.rs", 3, 5));
        tally.add(&moved("a.rs", 3, 5), &moved("a.rs", 4, 6));
        tally.add(&moved("a.rs", 3, 5), &Anchor::Lost);
        tally.add(&Anchor::Lost, &moved("a.rs", 1, 1));
        tally.add(&Anchor::Lost, &Anchor::Lost);
        assert_eq!(
            tally,
            Tally {
                tp: 1,
                fp: 2,
                missed: 2,
                survivors: 3,
                anchored: 3
            }
        );
        assert_eq!(tally.precision(), Some(1.0 / 3.0));
        assert_eq!(tally.recall(), Some(1.0 / 3.0));
    }

    #[test]
    fn a_tally_with_nothing_anchored_has_recall_zero_and_no_precision() {
        let mut tally = Tally::default();
        tally.add(&moved("a.rs", 1, 2), &Anchor::Lost);
        tally.add(&Anchor::Lost, &Anchor::Lost);
        assert_eq!(tally.precision(), None);
        assert_eq!(tally.recall(), Some(0.0));
    }

    #[test]
    fn rows_parse_into_anchors() {
        let kept = json!({"id": "c1", "file": "src/a.rs", "start": 3, "end": 9});
        let gone = json!({"id": "c2", "deleted": true});
        assert_eq!(anchor_of(&kept), Ok(moved("src/a.rs", 3, 9)));
        assert_eq!(anchor_of(&gone), Ok(Anchor::Lost));
    }

    #[test]
    fn a_range_that_ends_before_it_starts_is_refused() {
        let backwards = json!({"file": "a.rs", "start": 9, "end": 3});
        assert!(range_of(&backwards).is_err());
        let zero = json!({"file": "a.rs", "start": 0, "end": 3});
        assert!(range_of(&zero).is_err());
    }
}
