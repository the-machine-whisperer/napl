use crate::drift::anchor::rate;
use crate::drift::bars::{count_at_least, count_at_most, decide, Judged, Outcome, Plan, Verdict};
use crate::drift::part::Part;
use crate::summary::Status;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

const CLASSES: [&str; 4] = ["consistent", "code-deviates", "spec-outdated", "unclear"];
const RUNS: usize = 3;
const PINNED_ITEMS: u64 = 100;
const AGREEMENT: Plan = Plan { k: 75, n: 100 };
const PRECISION_CODE_DEVIATES: Plan = Plan { k: 19, n: 30 };
const PRECISION_SPEC_OUTDATED: Plan = Plan { k: 12, n: 20 };
const RECALL_CODE_DEVIATES: Plan = Plan { k: 15, n: 30 };
const RECALL_SPEC_OUTDATED: Plan = Plan { k: 9, n: 20 };
const UNCLEAR_AT_MOST: Plan = Plan { k: 25, n: 100 };
const FLIPS_AT_MOST: Plan = Plan { k: 14, n: 100 };
const KILL_AT_OR_BELOW: u64 = 64;

pub type Labels = Vec<(String, &'static str)>;
pub type Verdicts = BTreeMap<String, Vec<&'static str>>;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Class {
    pub labelled: u64,
    pub verdicts: u64,
    pub hits: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Scored {
    pub items: u64,
    pub agreement: u64,
    pub classes: BTreeMap<&'static str, Class>,
    pub unclear: u64,
    pub flips: u64,
}

fn known_class(value: &str, what: &str) -> Result<&'static str, String> {
    CLASSES
        .iter()
        .find(|class| **class == value)
        .copied()
        .ok_or_else(|| format!("{what} `{value}` is not one of {}", CLASSES.join(", ")))
}

fn table(path: &Path, header: &str) -> Result<Vec<Vec<String>>, String> {
    let body = fs::read_to_string(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let mut lines = body
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.is_empty());
    if lines.next() != Some(header) {
        return Err(format!(
            "{} must start with the header `{header}`",
            path.display()
        ));
    }
    let width = header.split(',').count();
    lines
        .map(|line| {
            let cells: Vec<String> = line
                .split(',')
                .map(|cell| cell.trim().to_string())
                .collect();
            if cells.len() == width && cells.iter().all(|cell| !cell.is_empty()) {
                Ok(cells)
            } else {
                Err(format!(
                    "{}: `{line}` does not have {width} filled cells",
                    path.display()
                ))
            }
        })
        .collect()
}

pub fn read_labels(path: &Path) -> Result<Labels, String> {
    let mut seen = BTreeSet::new();
    table(path, "item,label")?
        .into_iter()
        .map(|cells| {
            if !seen.insert(cells[0].clone()) {
                return Err(format!(
                    "{}: item {} is labelled twice",
                    path.display(),
                    cells[0]
                ));
            }
            Ok((cells[0].clone(), known_class(&cells[1], "label")?))
        })
        .collect()
}

pub fn read_verdicts(path: &Path) -> Result<Verdicts, String> {
    let mut by_item: BTreeMap<String, BTreeMap<String, &'static str>> = BTreeMap::new();
    for cells in table(path, "item,run,verdict")? {
        let verdict = known_class(&cells[2], "verdict")?;
        if by_item
            .entry(cells[0].clone())
            .or_default()
            .insert(cells[1].clone(), verdict)
            .is_some()
        {
            return Err(format!(
                "{}: item {} has run {} twice",
                path.display(),
                cells[0],
                cells[1]
            ));
        }
    }
    by_item
        .into_iter()
        .map(|(item, runs)| {
            if runs.len() == RUNS {
                Ok((item, runs.into_values().collect()))
            } else {
                Err(format!(
                    "{}: item {item} has {} runs, expected {RUNS}",
                    path.display(),
                    runs.len()
                ))
            }
        })
        .collect()
}

fn settled(runs: &[&'static str]) -> &'static str {
    CLASSES
        .iter()
        .find(|class| runs.iter().filter(|run| run == class).count() * 2 > runs.len())
        .copied()
        .unwrap_or("unclear")
}

pub fn score(labels: &[(String, &'static str)], verdicts: &Verdicts) -> Result<Scored, String> {
    let labelled: BTreeSet<&str> = labels.iter().map(|(item, _)| item.as_str()).collect();
    if let Some(item) = verdicts
        .keys()
        .find(|item| !labelled.contains(item.as_str()))
    {
        return Err(format!("item {item} has verdicts but no label"));
    }
    let mut scored = Scored {
        items: labels.len() as u64,
        agreement: 0,
        classes: CLASSES
            .iter()
            .map(|class| (*class, Class::default()))
            .collect(),
        unclear: 0,
        flips: 0,
    };
    for (item, label) in labels {
        let runs = verdicts
            .get(item)
            .ok_or_else(|| format!("item {item} is labelled but has no verdicts"))?;
        let verdict = settled(runs);
        if let Some(class) = scored.classes.get_mut(label) {
            class.labelled += 1;
        }
        if let Some(class) = scored.classes.get_mut(verdict) {
            class.verdicts += 1;
            if verdict == *label {
                class.hits += 1;
            }
        }
        if verdict == *label {
            scored.agreement += 1;
        }
        if verdict == "unclear" {
            scored.unclear += 1;
        }
        if runs.iter().any(|run| *run != runs[0]) {
            scored.flips += 1;
        }
    }
    Ok(scored)
}

fn class_of<'a>(scored: &'a Scored, name: &str) -> &'a Class {
    scored.classes.get(name).unwrap_or(&Class {
        labelled: 0,
        verdicts: 0,
        hits: 0,
    })
}

fn bars(scored: &Scored) -> Vec<Judged> {
    let deviates = class_of(scored, "code-deviates");
    let outdated = class_of(scored, "spec-outdated");
    vec![
        Judged {
            name: "agreement",
            verdict: count_at_least("agreement", scored.agreement, scored.items, AGREEMENT),
        },
        Judged {
            name: "precision_code_deviates",
            verdict: count_at_least(
                "precision_code_deviates",
                deviates.hits,
                deviates.verdicts,
                PRECISION_CODE_DEVIATES,
            ),
        },
        Judged {
            name: "precision_spec_outdated",
            verdict: count_at_least(
                "precision_spec_outdated",
                outdated.hits,
                outdated.verdicts,
                PRECISION_SPEC_OUTDATED,
            ),
        },
        Judged {
            name: "recall_code_deviates",
            verdict: count_at_least(
                "recall_code_deviates",
                deviates.hits,
                deviates.labelled,
                RECALL_CODE_DEVIATES,
            ),
        },
        Judged {
            name: "recall_spec_outdated",
            verdict: count_at_least(
                "recall_spec_outdated",
                outdated.hits,
                outdated.labelled,
                RECALL_SPEC_OUTDATED,
            ),
        },
        Judged {
            name: "unclear_at_most",
            verdict: count_at_most(
                "unclear_at_most",
                scored.unclear,
                scored.items,
                UNCLEAR_AT_MOST,
            ),
        },
        Judged {
            name: "flips_at_most",
            verdict: count_at_most("flips_at_most", scored.flips, scored.items, FLIPS_AT_MOST),
        },
    ]
}

fn band(scored: &Scored, judged: &[Judged]) -> Value {
    if judged
        .iter()
        .any(|bar| matches!(bar.verdict, Verdict::Undecided(_, _)))
    {
        return Value::Null;
    }
    let every_bar = judged.iter().all(|bar| bar.verdict == Verdict::Pass);
    if every_bar {
        json!("PASS")
    } else if scored.agreement <= KILL_AT_OR_BELOW {
        json!("KILL")
    } else {
        json!("PARTIAL")
    }
}

fn class_json(class: &Class) -> Value {
    json!({
        "labelled": class.labelled,
        "verdicts": class.verdicts,
        "hits": class.hits,
        "precision": rate(class.hits, class.verdicts),
        "recall": rate(class.hits, class.labelled),
    })
}

fn metrics_json(scored: &Scored, judged: &[Judged], outcome: &Outcome) -> Value {
    let classes: Map<String, Value> = scored
        .classes
        .iter()
        .map(|(name, class)| ((*name).to_string(), class_json(class)))
        .collect();
    json!({
        "items": scored.items,
        "agreement": {"hits": scored.agreement, "n": scored.items, "rate": rate(scored.agreement, scored.items)},
        "classes": classes,
        "unclear": {"verdicts": scored.unclear, "n": scored.items, "share": rate(scored.unclear, scored.items)},
        "flips": {"bundles": scored.flips, "n": scored.items, "share": rate(scored.flips, scored.items)},
        "band": band(scored, judged),
        "weak_bars": ["precision_spec_outdated", "recall_spec_outdated"],
        "bars": outcome.bars,
        "undecided": outcome.undecided,
    })
}

fn thresholds_json() -> Value {
    json!({
        "agreement": AGREEMENT.to_json(),
        "precision_code_deviates": PRECISION_CODE_DEVIATES.to_json(),
        "precision_spec_outdated": PRECISION_SPEC_OUTDATED.to_json(),
        "recall_code_deviates": RECALL_CODE_DEVIATES.to_json(),
        "recall_spec_outdated": RECALL_SPEC_OUTDATED.to_json(),
        "unclear_at_most": UNCLEAR_AT_MOST.to_json(),
        "flips_at_most": FLIPS_AT_MOST.to_json(),
    })
}

pub fn judge(scored: &Scored) -> Part {
    if scored.items != PINNED_ITEMS {
        let outcome = Outcome {
            status: Status::CannotDecide,
            reason: Some("n-mismatch".to_string()),
            bars: Value::Null,
            undecided: vec![format!(
                "{} labelled pairs, the planning n is {PINNED_ITEMS}, so no planning count is applied",
                scored.items
            )],
        };
        let mut metrics = metrics_json(scored, &[], &outcome);
        if let Some(map) = metrics.as_object_mut() {
            map.insert("band".to_string(), Value::Null);
        }
        return Part {
            name: "s06",
            status: outcome.status,
            reason: outcome.reason,
            metrics,
            thresholds: Value::Object(Map::new()),
            bin: None,
        };
    }
    let judged = bars(scored);
    let outcome = decide(&judged);
    Part {
        name: "s06",
        status: outcome.status,
        reason: outcome.reason.clone(),
        metrics: metrics_json(scored, &judged, &outcome),
        thresholds: thresholds_json(),
        bin: None,
    }
}

pub fn run(labels: &str, verdicts: Option<&str>) -> Result<Part, String> {
    let labels = read_labels(Path::new(labels))?;
    let Some(verdicts) = verdicts.filter(|path| Path::new(path).is_file()) else {
        return Ok(Part::cannot_decide(
            "s06",
            "sut-absent",
            json!({"detail": "the judge's verdicts file was not given or does not exist"}),
        ));
    };
    let verdicts = read_verdicts(Path::new(verdicts))?;
    Ok(judge(&score(&labels, &verdicts)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drift::corpus::tests::scratch;

    fn labels_of(rows: &[(&str, &'static str)]) -> Labels {
        rows.iter()
            .map(|(item, label)| ((*item).to_string(), *label))
            .collect()
    }

    fn verdicts_of(rows: &[(&str, [&'static str; 3])]) -> Verdicts {
        rows.iter()
            .map(|(item, runs)| ((*item).to_string(), runs.to_vec()))
            .collect()
    }

    const C: &str = "consistent";
    const D: &str = "code-deviates";
    const S: &str = "spec-outdated";
    const U: &str = "unclear";

    fn ten_rows() -> (Labels, Verdicts) {
        let labels = labels_of(&[
            ("p01", C),
            ("p02", C),
            ("p03", C),
            ("p04", C),
            ("p05", D),
            ("p06", D),
            ("p07", D),
            ("p08", S),
            ("p09", S),
            ("p10", U),
        ]);
        let verdicts = verdicts_of(&[
            ("p01", [C, C, C]),
            ("p02", [C, C, D]),
            ("p03", [D, D, D]),
            ("p04", [C, S, U]),
            ("p05", [D, D, D]),
            ("p06", [D, D, S]),
            ("p07", [C, C, C]),
            ("p08", [S, S, U]),
            ("p09", [D, D, D]),
            ("p10", [U, U, U]),
        ]);
        (labels, verdicts)
    }

    #[test]
    fn ten_hand_computed_rows_give_the_hand_computed_counts() {
        let (labels, verdicts) = ten_rows();
        let scored = score(&labels, &verdicts).unwrap();
        assert_eq!(scored.items, 10);
        assert_eq!(scored.agreement, 6);
        assert_eq!(scored.unclear, 2);
        assert_eq!(scored.flips, 4);
        let deviates = &scored.classes["code-deviates"];
        assert_eq!(
            (deviates.labelled, deviates.verdicts, deviates.hits),
            (3, 4, 2)
        );
        let outdated = &scored.classes["spec-outdated"];
        assert_eq!(
            (outdated.labelled, outdated.verdicts, outdated.hits),
            (2, 1, 1)
        );
        let consistent = &scored.classes["consistent"];
        assert_eq!(
            (consistent.labelled, consistent.verdicts, consistent.hits),
            (4, 3, 2)
        );
    }

    #[test]
    fn a_split_with_no_majority_settles_as_unclear() {
        assert_eq!(settled(&[C, S, U]), "unclear");
        assert_eq!(settled(&[C, C, U]), "consistent");
        assert_eq!(settled(&[D, S, D]), "code-deviates");
        assert_eq!(settled(&[S, S, S]), "spec-outdated");
    }

    #[test]
    fn ten_rows_are_n_mismatch_with_the_counts_kept() {
        let (labels, verdicts) = ten_rows();
        let part = judge(&score(&labels, &verdicts).unwrap());
        assert_eq!(part.status, Status::CannotDecide);
        assert_eq!(part.reason.as_deref(), Some("n-mismatch"));
        assert_eq!(part.thresholds, json!({}));
        assert_eq!(part.metrics["agreement"]["hits"], json!(6));
        assert_eq!(part.metrics["unclear"]["verdicts"], json!(2));
        assert_eq!(part.metrics["flips"]["bundles"], json!(4));
        assert_eq!(
            part.metrics["classes"]["code-deviates"]["precision"],
            json!(0.5)
        );
        assert_eq!(
            part.metrics["classes"]["code-deviates"]["recall"],
            json!(2.0 / 3.0)
        );
        assert_eq!(part.metrics["band"], Value::Null);
    }

    fn hundred(agree_mix: &[(&'static str, usize, usize)]) -> (Labels, Verdicts) {
        let mut labels = Vec::new();
        let mut verdicts = BTreeMap::new();
        let mut index = 0;
        for (label, count, right) in agree_mix {
            for number in 0..*count {
                let item = format!("p{index:03}");
                index += 1;
                labels.push((item.clone(), *label));
                let wrong = if *label == C { U } else { C };
                let said = if number < *right { *label } else { wrong };
                verdicts.insert(item, vec![said; 3]);
            }
        }
        (labels, verdicts)
    }

    #[test]
    fn a_hundred_pairs_at_the_planning_mix_decide_each_bar_at_its_planning_count() {
        let (labels, verdicts) = hundred(&[(C, 40, 40), (D, 30, 30), (S, 20, 20), (U, 10, 10)]);
        let part = judge(&score(&labels, &verdicts).unwrap());
        assert_eq!(part.status, Status::Pass, "{:?}", part.reason);
        assert_eq!(part.metrics["bars"]["unclear_at_most"], "pass");
        assert_eq!(part.metrics["bars"]["agreement"], "pass");
        assert_eq!(part.thresholds["agreement"], json!({"k": 75, "n": 100}));
        assert_eq!(
            part.thresholds["precision_code_deviates"],
            json!({"k": 19, "n": 30})
        );
        assert_eq!(
            part.thresholds["precision_spec_outdated"],
            json!({"k": 12, "n": 20})
        );
        assert_eq!(
            part.thresholds["recall_code_deviates"],
            json!({"k": 15, "n": 30})
        );
        assert_eq!(
            part.thresholds["recall_spec_outdated"],
            json!({"k": 9, "n": 20})
        );
        assert_eq!(
            part.thresholds["unclear_at_most"],
            json!({"k": 25, "n": 100})
        );
        assert_eq!(part.thresholds["flips_at_most"], json!({"k": 14, "n": 100}));
    }

    #[test]
    fn a_flawless_judge_at_the_planning_mix_passes_every_bar() {
        let (labels, verdicts) = hundred(&[(C, 40, 40), (D, 30, 30), (S, 20, 20), (U, 10, 10)]);
        let scored = score(&labels, &verdicts).unwrap();
        assert_eq!(
            (scored.agreement, scored.unclear, scored.flips),
            (100, 10, 0)
        );
        let judged = bars(&scored);
        let outcome = decide(&judged);
        assert_eq!(outcome.status, Status::Pass);
        assert_eq!(band(&scored, &judged), json!("PASS"));
    }

    #[test]
    fn the_bands_follow_the_agreement_count() {
        let mix = |right_in_consistent: usize| {
            hundred(&[
                (C, 40, right_in_consistent),
                (D, 30, 30),
                (S, 20, 20),
                (U, 10, 10),
            ])
        };
        let (labels, verdicts) = mix(15);
        let partial = judge(&score(&labels, &verdicts).unwrap());
        assert_eq!(partial.metrics["agreement"]["hits"], json!(75));
        assert_eq!(partial.metrics["band"], json!("PARTIAL"));
        assert_eq!(partial.status, Status::Fail);
        let (labels, verdicts) = mix(10);
        let part = judge(&score(&labels, &verdicts).unwrap());
        assert_eq!(part.metrics["agreement"]["hits"], json!(70));
        assert_eq!(part.metrics["band"], json!("PARTIAL"));
        let (labels, verdicts) = mix(4);
        let part = judge(&score(&labels, &verdicts).unwrap());
        assert_eq!(part.metrics["agreement"]["hits"], json!(64));
        assert_eq!(part.metrics["band"], json!("KILL"));
        assert_eq!(part.status, Status::Fail);
    }

    #[test]
    fn a_class_count_off_its_planning_n_leaves_that_bar_undecided() {
        let (labels, verdicts) = hundred(&[(C, 41, 41), (D, 29, 29), (S, 20, 20), (U, 10, 10)]);
        let part = judge(&score(&labels, &verdicts).unwrap());
        assert_eq!(part.metrics["bars"]["recall_code_deviates"], "undecided");
        assert_eq!(part.metrics["bars"]["agreement"], "pass");
        assert_eq!(part.status, Status::CannotDecide);
        assert_eq!(part.reason.as_deref(), Some("n-mismatch"));
    }

    #[test]
    fn flips_count_the_bundles_whose_runs_disagree() {
        let labels = labels_of(&[("a", C), ("b", C), ("c", C)]);
        let verdicts = verdicts_of(&[("a", [C, C, C]), ("b", [C, D, C]), ("c", [D, S, U])]);
        let scored = score(&labels, &verdicts).unwrap();
        assert_eq!(scored.flips, 2);
        assert_eq!(scored.agreement, 2);
        assert_eq!(scored.unclear, 1);
    }

    #[test]
    fn files_are_read_and_bad_files_are_named() {
        let dir = scratch("semantic-files");
        let labels = dir.join("labels.csv");
        fs::write(&labels, "item,label\np1,consistent\np2,unclear\n").unwrap();
        assert_eq!(read_labels(&labels).unwrap().len(), 2);
        fs::write(&labels, "item,label\np1,consistent\np1,unclear\n").unwrap();
        assert!(read_labels(&labels).unwrap_err().contains("twice"));
        fs::write(&labels, "item,label\np1,maybe\n").unwrap();
        assert!(read_labels(&labels).unwrap_err().contains("maybe"));
        fs::write(&labels, "item,rater,value\np1,r1,consistent\n").unwrap();
        assert!(read_labels(&labels).unwrap_err().contains("header"));
        fs::write(&labels, "item,label\np1\n").unwrap();
        assert!(read_labels(&labels).is_err());
        let verdicts = dir.join("verdicts.csv");
        fs::write(
            &verdicts,
            "item,run,verdict\np1,1,consistent\np1,2,consistent\n",
        )
        .unwrap();
        assert!(read_verdicts(&verdicts).unwrap_err().contains("2 runs"));
        fs::write(
            &verdicts,
            "item,run,verdict\np1,1,consistent\np1,1,consistent\np1,2,consistent\n",
        )
        .unwrap();
        assert!(read_verdicts(&verdicts).unwrap_err().contains("twice"));
        fs::write(
            &verdicts,
            "item,run,verdict\np1,1,consistent\np1,2,unclear\np1,3,consistent\n",
        )
        .unwrap();
        assert_eq!(read_verdicts(&verdicts).unwrap()["p1"], vec![C, U, C]);
    }

    #[test]
    fn an_item_without_a_counterpart_is_an_error() {
        let labels = labels_of(&[("a", C)]);
        assert!(score(&labels, &verdicts_of(&[]))
            .unwrap_err()
            .contains("no verdicts"));
        let extra = verdicts_of(&[("a", [C, C, C]), ("z", [C, C, C])]);
        assert!(score(&labels, &extra).unwrap_err().contains("no label"));
    }

    #[test]
    fn a_missing_verdicts_file_is_sut_absent() {
        let dir = scratch("semantic-absent");
        let labels = dir.join("labels.csv");
        fs::write(&labels, "item,label\np1,consistent\n").unwrap();
        let part = run(labels.to_str().unwrap(), None).unwrap();
        assert_eq!(part.reason.as_deref(), Some("sut-absent"));
        let gone = dir.join("nope.csv");
        let part = run(labels.to_str().unwrap(), gone.to_str()).unwrap();
        assert_eq!(part.reason.as_deref(), Some("sut-absent"));
    }
}
