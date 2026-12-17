#![cfg(feature = "proto-linemap")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use napl_store::store_linemap::align::Alignment;
use napl_store::store_linemap::anchor::similarity_percent;
use napl_store::store_linemap::anchor::{reanchor, Claim};
use napl_store::store_linemap::fingerprint::{indent_of, is_deep, loose_len_of, LineMap, Syntax};
use napl_store::store_linemap::object::{
    decode, envelope, get, name_of, payload, put, ObjectError,
};
use napl_store::store_linemap::xdiff::{changed_between, changed_lines, trimmed_tail_lines};
use std::collections::{BTreeMap, BTreeSet};

fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/rigs/linemap-tests")
        .join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn map(text: &str) -> LineMap {
    LineMap::from_bytes(text.as_bytes(), Syntax::Text)
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }
}

const VOCABULARY: [&str; 14] = [
    "}",
    "    }",
    "        }",
    "",
    "    return value;",
    "fn main() {",
    "    if ready {",
    "        step();",
    "    } else {",
    "        retry();",
    "\t\tlet x = 1;",
    "// note",
    "    let y = 2;",
    "  ",
];

const DEEP_COLUMNS: [usize; 10] = [57, 61, 62, 63, 70, 120, 199, 200, 201, 240];
const DEEP_BODIES: [&str; 4] = ["}", "x();", "// deep", ""];
const CASES: usize = 420;

fn deep_line(rng: &mut Rng) -> String {
    let columns = DEEP_COLUMNS[rng.below(DEEP_COLUMNS.len())];
    let body = DEEP_BODIES[rng.below(DEEP_BODIES.len())];
    if rng.below(4) == 0 {
        format!("{}{}", "\t".repeat(columns / 8), body)
    } else {
        format!("{}{}", " ".repeat(columns), body)
    }
}

fn random_lines(rng: &mut Rng, count: usize, unique: &mut usize, deep: bool) -> Vec<String> {
    (0..count)
        .map(|_| {
            if deep && rng.below(2) == 0 {
                deep_line(rng)
            } else if rng.below(3) == 0 {
                *unique += 1;
                format!(
                    "{}let unique_{} = {};",
                    " ".repeat(rng.below(3) * 4),
                    unique,
                    rng.below(9)
                )
            } else {
                VOCABULARY[rng.below(VOCABULARY.len())].to_string()
            }
        })
        .collect()
}

fn tail_lines(rng: &mut Rng, unique: &mut usize, deep: bool) -> Vec<String> {
    let count = 25 + rng.below(220);
    let mut lines = random_lines(rng, count, unique, deep);
    for line in lines.iter_mut() {
        if rng.below(2) == 0 {
            *unique += 1;
            *line = format!("tail {} {}", unique, "w".repeat(rng.below(60)));
        }
    }
    lines
}

fn edited(rng: &mut Rng, old: &[String], unique: &mut usize, deep: bool) -> Vec<String> {
    let mut lines = old.to_vec();
    for _ in 0..1 + rng.below(6) {
        let at = rng.below(lines.len() + 1);
        match rng.below(3) {
            0 if at < lines.len() => {
                let span = (1 + rng.below(4)).min(lines.len() - at);
                lines.drain(at..at + span);
            }
            1 => {
                let count = 1 + rng.below(4);
                let fresh = random_lines(rng, count, unique, deep);
                lines.splice(at..at, fresh);
            }
            _ if at < lines.len() => {
                let span = (1 + rng.below(3)).min(lines.len() - at);
                let count = 1 + rng.below(3);
                let fresh = random_lines(rng, count, unique, deep);
                lines.splice(at..at + span, fresh);
            }
            _ => {}
        }
    }
    lines
}

fn repetitive_lines(rng: &mut Rng, count: usize, unique: &mut usize) -> Vec<String> {
    (0..count)
        .map(|_| {
            if rng.below(6) == 0 {
                *unique += 1;
                format!("unique {unique}")
            } else {
                VOCABULARY[rng.below(3)].to_string()
            }
        })
        .collect()
}

fn heavily_edited(rng: &mut Rng, old: &[String], unique: &mut usize) -> Vec<String> {
    let mut lines = old.to_vec();
    for _ in 0..2 + rng.below(5) {
        let at = rng.below(lines.len());
        let span = (3 + rng.below(10)).min(lines.len() - at);
        let fresh: Vec<String> = (0..3 + rng.below(10))
            .map(|_| {
                *unique += 1;
                format!("fresh {unique}")
            })
            .collect();
        lines.splice(at..at + span, fresh);
    }
    lines
}

#[derive(Clone, Copy)]
enum Ending {
    Plain,
    CrLf,
    LoneCr,
}

fn text_of(lines: &[String], ending: Ending, final_newline: bool) -> String {
    let mut text: String = lines
        .iter()
        .map(|line| match ending {
            Ending::Plain => format!("{line}\n"),
            Ending::CrLf => format!("{line}\r\n"),
            Ending::LoneCr if line.len() % 3 == 0 => format!("{line}\r\n"),
            Ending::LoneCr => format!("{line}\n"),
        })
        .collect();
    if !final_newline {
        text.pop();
    }
    text
}

fn count_lines(text: &str) -> usize {
    text.matches('\n').count() + usize::from(!text.is_empty() && !text.ends_with('\n'))
}

fn git_changed(dir: &Path, old: usize, new: usize) -> (Vec<bool>, Vec<bool>) {
    let output = Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "core.quotePath=off",
            "diff",
            "--no-index",
            "--no-color",
            "-U0",
            "--diff-algorithm=myers",
            "--indent-heuristic",
            "--",
            "old.txt",
            "new.txt",
        ])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("the differential test needs a git binary it can spawn");
    let mut old_changed = vec![false; old];
    let mut new_changed = vec![false; new];
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        if !line.starts_with("@@ ") {
            continue;
        }
        let fields: Vec<&str> = line.split_whitespace().collect();
        let (old_start, old_len) = range_of(fields[1].trim_start_matches('-'));
        let (new_start, new_len) = range_of(fields[2].trim_start_matches('+'));
        let old_first = if old_len == 0 {
            old_start + 1
        } else {
            old_start
        };
        let new_first = if new_len == 0 {
            new_start + 1
        } else {
            new_start
        };
        for index in old_first..old_first + old_len {
            old_changed[index - 1] = true;
        }
        for index in new_first..new_first + new_len {
            new_changed[index - 1] = true;
        }
    }
    (old_changed, new_changed)
}

fn range_of(field: &str) -> (usize, usize) {
    match field.split_once(',') {
        Some((start, len)) => (start.parse().unwrap(), len.parse().unwrap()),
        None => (field.parse().unwrap(), 1),
    }
}

#[derive(Default)]
struct Coverage {
    long_tail: usize,
    deep: usize,
    unterminated: usize,
    carriage_return: usize,
    trimmed: usize,
    trim_decides: usize,
}

#[test]
fn the_diff_agrees_with_git_on_random_edits() {
    let dir = scratch("differential");
    let mut rng = Rng(0x9e3779b97f4a7c15);
    let mut unique = 0;
    let mut compared = 0;
    let mut coverage = Coverage::default();
    let mut disagreements = Vec::new();
    for case in 0..CASES {
        let long_tail = case % 3 == 0;
        let deep = case % 5 == 1 || case % 5 == 4;
        let ending = match case % 7 {
            3 => Ending::CrLf,
            5 => Ending::LoneCr,
            _ => Ending::Plain,
        };
        let (old_final, new_final) = match case % 4 {
            2 => match rng.below(3) {
                0 => (false, true),
                1 => (true, false),
                _ => (false, false),
            },
            _ => (true, true),
        };
        let size = 3 + rng.below(if case % 11 == 0 { 400 } else { 60 });
        let repetitive = case % 4 == 3;
        let mut old = if repetitive {
            repetitive_lines(&mut rng, size.max(40), &mut unique)
        } else {
            random_lines(&mut rng, size, &mut unique, deep)
        };
        let mut new = if repetitive {
            heavily_edited(&mut rng, &old, &mut unique)
        } else {
            edited(&mut rng, &old, &mut unique, deep)
        };
        if long_tail {
            let tail = tail_lines(&mut rng, &mut unique, deep);
            old.extend(tail.clone());
            new.extend(tail);
        }
        let old_text = text_of(&old, ending, old_final);
        let new_text = text_of(&new, ending, new_final);
        fs::write(dir.join("old.txt"), &old_text).unwrap();
        fs::write(dir.join("new.txt"), &new_text).unwrap();
        let (git_old, git_new) = git_changed(&dir, count_lines(&old_text), count_lines(&new_text));
        let (old_map, new_map) = (map(&old_text), map(&new_text));
        let mine = changed_between(&old_map, &new_map);
        let untrimmed = changed_lines(&old_map.prints, &new_map.prints);
        compared += 1;
        coverage.long_tail += usize::from(long_tail);
        coverage.deep += usize::from(deep);
        coverage.unterminated += usize::from(!old_final || !new_final);
        coverage.carriage_return += usize::from(!matches!(ending, Ending::Plain));
        coverage.trimmed += usize::from(trimmed_tail_lines(&old_map, &new_map) > 0);
        coverage.trim_decides += usize::from(mine != untrimmed);
        if mine.old != git_old || mine.new != git_new {
            disagreements.push(case);
        }
    }
    assert_eq!(compared, CASES);
    assert!(coverage.long_tail >= 100, "{}", coverage.long_tail);
    assert!(coverage.deep >= 100, "{}", coverage.deep);
    assert!(coverage.unterminated >= 100, "{}", coverage.unterminated);
    assert!(
        coverage.carriage_return >= 100,
        "{}",
        coverage.carriage_return
    );
    assert!(coverage.trimmed >= 20, "{}", coverage.trimmed);
    assert!(coverage.trim_decides >= 1, "{}", coverage.trim_decides);
    assert!(
        disagreements.is_empty(),
        "the diff differs from git on cases {disagreements:?}"
    );
}

#[test]
fn a_fingerprint_carries_its_indent_and_loose_length() {
    let tab = LineMap::from_bytes(b"\t\tlet x = 1;\n", Syntax::Rust);
    assert_eq!(indent_of(tab.prints[0]), 16);
    assert_eq!(loose_len_of(tab.prints[0]), "letx=1;".len() as u32);
    let blank = LineMap::from_bytes(b"   \n", Syntax::Rust);
    assert_eq!(indent_of(blank.prints[0]), -1);
    assert_eq!(loose_len_of(blank.prints[0]), 0);
    let script = LineMap::from_bytes(b"f(a, b);\n", Syntax::Script);
    assert_eq!(loose_len_of(script.prints[0]), "f(ab)".len() as u32);
}

#[test]
fn a_last_line_without_a_newline_differs_from_the_same_line_with_one() {
    let with = map("a\nb\n");
    let without = map("a\nb");
    assert_eq!(with.len(), 2);
    assert_eq!(without.len(), 2);
    assert_eq!(with.prints[0], without.prints[0]);
    assert_ne!(with.prints[1], without.prints[1]);
}

#[test]
fn an_object_costs_four_bytes_per_line_plus_fixed_framing() {
    let root = scratch("object-bytes");
    let small = put(&root, b"one\ntwo\nthree\n", Syntax::Text).unwrap();
    let big_text: String = (0..1000).map(|line| format!("line {line}\n")).collect();
    let big = put(&root, big_text.as_bytes(), Syntax::Text).unwrap();
    let header = |length: usize| format!("napl-store line-map v1 {length}\n").len();
    assert_eq!(small.lines, 3);
    assert_eq!(big.lines, 1000);
    assert_eq!(small.bytes as usize, 4 * 3 + 33 + header(4 * 3 + 33));
    assert_eq!(big.bytes as usize, 4 * 1000 + 33 + header(4 * 1000 + 33));
    assert!(small.created && big.created);
}

#[test]
fn an_unchanged_file_is_stored_once() {
    let root = scratch("object-dedupe");
    let first = put(&root, b"a\nb\nc\n", Syntax::Rust).unwrap();
    let again = put(&root, b"a\nb\nc\n", Syntax::Rust).unwrap();
    let other = put(&root, b"a\nb\nd\n", Syntax::Rust).unwrap();
    assert!(first.created);
    assert!(!again.created);
    assert_eq!(first.name, again.name);
    assert_ne!(first.name, other.name);
    let files = fs::read_dir(root.join("objects"))
        .unwrap()
        .flat_map(|fanout| fs::read_dir(fanout.unwrap().path()).unwrap())
        .count();
    assert_eq!(files, 2);
}

#[test]
fn an_object_reads_back_and_a_damaged_one_is_refused() {
    let root = scratch("object-roundtrip");
    let stored = put(&root, b"x = 1\ny = 2\n", Syntax::Python).unwrap();
    let decoded = get(&root, &stored.name).unwrap().unwrap();
    assert_eq!(
        decoded.map,
        LineMap::from_bytes(b"x = 1\ny = 2\n", Syntax::Python)
    );
    assert!(get(&root, "ff00").unwrap().is_none());
    let framed = envelope(&payload(&decoded.map, &decoded.file_hash));
    assert_eq!(name_of(&framed), stored.name);
    let mut short = framed.clone();
    short.pop();
    assert_eq!(decode(&short), Err(ObjectError::Length));
    let wrong_kind = String::from_utf8_lossy(&framed).replacen("line-map", "tree", 1);
    assert_eq!(decode(wrong_kind.as_bytes()), Err(ObjectError::Kind));
}

fn named(texts: &[(&str, &str)]) -> BTreeMap<String, LineMap> {
    texts
        .iter()
        .map(|(path, text)| {
            (
                (*path).to_string(),
                LineMap::from_bytes(text.as_bytes(), Syntax::of_path(path)),
            )
        })
        .collect()
}

fn claim(id: &str, file: &str, start: usize, end: usize) -> Claim {
    Claim {
        id: id.to_string(),
        file: file.to_string(),
        start,
        end,
    }
}

#[test]
fn a_claim_moves_with_the_lines_inserted_above_it() {
    let before = named(&[("a.rs", "one\ntwo\nthree\nfour\n")]);
    let after = named(&[("a.rs", "new\nnew2\none\ntwo\nthree\nfour\n")]);
    let names: BTreeSet<String> = before.keys().cloned().collect();
    let answer = reanchor(&before, &after, &names, &[claim("c", "a.rs", 2, 3)], true);
    let spot = answer.placements[0].spot.as_ref().unwrap();
    assert_eq!((spot.start, spot.end), (4, 5));
    assert_eq!(answer.uncovered.len(), 1);
    assert_eq!((answer.uncovered[0].start, answer.uncovered[0].end), (1, 2));
}

#[test]
fn a_claim_on_removed_lines_is_lost_and_one_straddling_them_shrinks() {
    let before = named(&[("a.rs", "keep1\nold1\nold2\nkeep2\n")]);
    let after = named(&[("a.rs", "keep1\nkeep2\n")]);
    let names: BTreeSet<String> = before.keys().cloned().collect();
    let claims = [claim("gone", "a.rs", 2, 3), claim("edge", "a.rs", 1, 3)];
    let answer = reanchor(&before, &after, &names, &claims, false);
    assert!(answer.placements[0].spot.is_none());
    let edge = answer.placements[1].spot.as_ref().unwrap();
    assert_eq!((edge.start, edge.end), (1, 1));
}

#[test]
fn a_renamed_file_carries_its_claims_and_a_rewritten_one_does_not() {
    let body: String = (0..30)
        .map(|line| format!("statement number {line} here\n"))
        .collect();
    let tweaked = body.replace("number 7 ", "number seven ");
    let before = named(&[("src/old.rs", &body), ("src/lost.rs", &body)]);
    let rewritten: String = (0..30)
        .map(|line| format!("something else entirely {line}\n"))
        .collect();
    let after = named(&[("src/new.rs", &tweaked), ("src/other.rs", &rewritten)]);
    let names: BTreeSet<String> = before.keys().cloned().collect();
    let claims = [claim("moved", "src/old.rs", 10, 12)];
    let answer = reanchor(&before, &after, &names, &claims, false);
    let spot = answer.placements[0].spot.as_ref().unwrap();
    assert_eq!(
        (spot.file.as_str(), spot.start, spot.end),
        ("src/new.rs", 10, 12)
    );
    let only_rewritten = named(&[("src/other.rs", &rewritten)]);
    let lost = reanchor(&before, &only_rewritten, &names, &claims, false);
    assert!(lost.placements[0].spot.is_none());
}

#[test]
fn a_formatter_pass_keeps_the_claims_on_the_lines_it_rewrote() {
    let old = "const a = 1;\nconst b = call(x, y);\nconst c = 3;\n";
    let new = "const a = 1;\nconst b = call(\n  x,\n  y,\n);\nconst c = 3;\n";
    let before = named(&[("m.ts", old)]);
    let after = named(&[("m.ts", new)]);
    let names: BTreeSet<String> = before.keys().cloned().collect();
    let claims = [claim("fmt", "m.ts", 2, 2), claim("below", "m.ts", 3, 3)];
    let answer = reanchor(&before, &after, &names, &claims, false);
    let rewritten = answer.placements[0].spot.as_ref().unwrap();
    assert_eq!((rewritten.start, rewritten.end), (2, 2));
    let below = answer.placements[1].spot.as_ref().unwrap();
    assert_eq!((below.start, below.end), (6, 6));
}

#[test]
fn an_edit_that_is_not_formatting_deletes_the_claim_on_the_changed_line() {
    let before = named(&[("m.ts", "const a = 1;\nconst b = 2;\nconst c = 3;\n")]);
    let after = named(&[("m.ts", "const a = 1;\nconst b = 99;\nconst c = 3;\n")]);
    let names: BTreeSet<String> = before.keys().cloned().collect();
    let answer = reanchor(&before, &after, &names, &[claim("c", "m.ts", 2, 2)], false);
    assert!(answer.placements[0].spot.is_none());
}

#[test]
fn identical_maps_have_no_changes() {
    let same = map("a\nb\nc\n");
    let alignment = Alignment::between(&same, &same);
    assert!(alignment.changes.is_empty());
    assert_eq!(alignment.old_to_new, vec![Some(0), Some(1), Some(2)]);
}

fn print_of(line: &str) -> u32 {
    LineMap::from_bytes(format!("{line}\n").as_bytes(), Syntax::Text).prints[0]
}

#[test]
fn an_indent_is_exact_up_to_gits_cap_of_200_columns() {
    for columns in [0, 1, 7, 8, 61, 62, 63, 100, 199, 200, 201, 240, 250] {
        let print = print_of(&format!("{}x", " ".repeat(columns)));
        assert_eq!(
            indent_of(print),
            columns.min(200) as i32,
            "{columns} spaces"
        );
    }
    for tabs in [1, 7, 8, 25, 26, 40] {
        let print = print_of(&format!("{}x", "\t".repeat(tabs)));
        assert_eq!(indent_of(print), (8 * tabs).min(200) as i32, "{tabs} tabs");
    }
    assert_eq!(indent_of(print_of("  \t x")), 9);
    assert_eq!(indent_of(print_of("   ")), -1);
    assert_eq!(indent_of(print_of("")), -1);
    assert_eq!(indent_of(print_of(&" ".repeat(250))), 200);
}

#[test]
fn a_line_indented_62_columns_or_more_keeps_its_indent_but_not_its_loose_length() {
    let shallow = print_of(&format!("{}a b", " ".repeat(61)));
    let deep = print_of(&format!("{}a b", " ".repeat(62)));
    assert!(!is_deep(shallow));
    assert_eq!(loose_len_of(shallow), 2);
    assert!(is_deep(deep));
    assert_eq!(loose_len_of(deep), 0);
    assert_eq!(indent_of(deep), 62);
    assert_ne!(
        print_of(&format!("{}a", " ".repeat(70))),
        print_of(&format!("{}a", " ".repeat(71)))
    );
}

fn wrapped_call(pad: usize) -> (BTreeMap<String, LineMap>, BTreeMap<String, LineMap>) {
    let pad = " ".repeat(pad);
    let old = format!("const a = 1;\n{pad}const b = call(x, y);\nconst c = 3;\n");
    let new =
        format!("const a = 1;\n{pad}const b = call(\n{pad}x,\n{pad}y,\n{pad});\nconst c = 3;\n");
    (named(&[("m.ts", &old)]), named(&[("m.ts", &new)]))
}

#[test]
fn a_formatting_rewrite_is_read_as_formatting_up_to_61_columns_of_indent_and_not_beyond() {
    for (pad, kept) in [(4, true), (61, true), (62, false), (80, false)] {
        let (before, after) = wrapped_call(pad);
        let names: BTreeSet<String> = before.keys().cloned().collect();
        let answer = reanchor(
            &before,
            &after,
            &names,
            &[claim("fmt", "m.ts", 2, 2)],
            false,
        );
        assert_eq!(answer.placements[0].spot.is_some(), kept, "{pad} columns");
    }
}

#[test]
fn a_changed_line_at_the_edge_of_a_placed_claim_is_covered_by_it() {
    let (before, after) = wrapped_call(0);
    let names: BTreeSet<String> = before.keys().cloned().collect();
    let on_the_line = reanchor(&before, &after, &names, &[claim("c", "m.ts", 2, 2)], true);
    let spot = on_the_line.placements[0].spot.as_ref().unwrap();
    assert_eq!((spot.start, spot.end), (2, 2));
    let runs: Vec<(usize, usize)> = on_the_line
        .uncovered
        .iter()
        .map(|spot| (spot.start, spot.end))
        .collect();
    assert_eq!(runs, vec![(3, 5)]);
    let from_above = reanchor(&before, &after, &names, &[claim("c", "m.ts", 1, 2)], true);
    let spot = from_above.placements[0].spot.as_ref().unwrap();
    assert_eq!((spot.start, spot.end), (1, 2));
    let runs: Vec<(usize, usize)> = from_above
        .uncovered
        .iter()
        .map(|spot| (spot.start, spot.end))
        .collect();
    assert_eq!(runs, vec![(3, 5)]);
}

fn shared_and_fresh(shared: usize, total: usize) -> String {
    (0..total)
        .map(|line| {
            if line < shared {
                format!("shared {line:03}\n")
            } else {
                format!("fresh_ {line:03}\n")
            }
        })
        .collect()
}

#[test]
fn a_file_is_followed_as_a_rename_from_50_percent_similarity_and_not_below() {
    let old = shared_and_fresh(100, 100);
    for (shared, followed) in [(49, false), (50, true), (51, true)] {
        let new = shared_and_fresh(shared, 100);
        assert_eq!(similarity_percent(&map(&old), &map(&new)), shared as u64);
        let before = named(&[("src/old.rs", &old)]);
        let after = named(&[("src/new.rs", &new)]);
        let names: BTreeSet<String> = before.keys().cloned().collect();
        let answer = reanchor(
            &before,
            &after,
            &names,
            &[claim("c", "src/old.rs", 1, 3)],
            false,
        );
        let target = answer.placements[0]
            .spot
            .as_ref()
            .map(|spot| (spot.file.as_str(), spot.start, spot.end));
        let expected = followed.then_some(("src/new.rs", 1, 3));
        assert_eq!(target, expected, "{shared} percent");
    }
}

fn lines_of_width(count: usize, width: usize) -> String {
    (0..count)
        .map(|_| format!("{}\n", "x".repeat(width - 1)))
        .collect()
}

fn trimmed(old: &str, new: &str) -> usize {
    trimmed_tail_lines(&map(old), &map(new))
}

#[test]
fn git_trims_a_common_tail_in_whole_1024_byte_blocks_and_keeps_the_line_it_cuts() {
    let tail = lines_of_width(25, 100);
    let (old, new) = (format!("a\n{tail}"), format!("b\n{tail}"));
    assert_eq!(trimmed(&old, &new), 20);
    let stored = LineMap::from_prints(Syntax::Text, map(&old).prints);
    assert_eq!(trimmed_tail_lines(&stored, &map(&new)), 20);
    let short = lines_of_width(10, 100);
    assert_eq!(trimmed(&format!("a\n{short}"), &format!("b\n{short}")), 0);
    let one_long_line = "x".repeat(3000);
    assert_eq!(
        trimmed(
            &format!("a\n{one_long_line}"),
            &format!("b\n{one_long_line}")
        ),
        0
    );
    assert_eq!(trimmed(&tail, &tail), 20);
}

#[test]
fn the_shared_end_of_the_last_changed_line_can_carry_the_tail_over_a_block_boundary() {
    let tail = format!("{}{}", lines_of_width(31, 32), lines_of_width(1, 31));
    assert_eq!(tail.len(), 1023);
    let (old, new) = (format!("foo bar\n{tail}"), format!("baz bar\n{tail}"));
    assert_eq!(trimmed(&old, &new), 32);
    let stored = LineMap::from_prints(Syntax::Text, map(&old).prints);
    assert_eq!(trimmed_tail_lines(&stored, &map(&new)), 0);
}

#[test]
fn a_tail_trim_does_not_move_a_claim_or_hide_a_change_before_the_tail() {
    let tail = lines_of_width(60, 50);
    let before = named(&[("a.txt", &format!("one\ntwo\nthree\n{tail}"))]);
    let after = named(&[("a.txt", &format!("one\ntwenty\nthree\n{tail}"))]);
    let names: BTreeSet<String> = before.keys().cloned().collect();
    let answer = reanchor(
        &before,
        &after,
        &names,
        &[
            claim("a", "a.txt", 1, 1),
            claim("b", "a.txt", 2, 2),
            claim("c", "a.txt", 62, 63),
        ],
        true,
    );
    let spots: Vec<Option<(usize, usize)>> = answer
        .placements
        .iter()
        .map(|placement| placement.spot.as_ref().map(|spot| (spot.start, spot.end)))
        .collect();
    assert_eq!(spots, vec![Some((1, 1)), None, Some((62, 63))]);
    assert_eq!(answer.uncovered.len(), 1);
    assert_eq!((answer.uncovered[0].start, answer.uncovered[0].end), (2, 2));
}
