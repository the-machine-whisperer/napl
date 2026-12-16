use super::align::Alignment;
use super::anchor::similarity_percent;
use super::fingerprint::{LineMap, Syntax};

fn map(text: &str) -> LineMap {
    LineMap::from_bytes(text.as_bytes(), Syntax::Text)
}

#[test]
fn a_path_picks_its_loose_syntax_from_the_extension() {
    assert_eq!(Syntax::of_path("a/b.tsx"), Syntax::Script);
    assert_eq!(Syntax::of_path("a/b.mjs"), Syntax::Script);
    assert_eq!(Syntax::of_path("b.py"), Syntax::Python);
    assert_eq!(Syntax::of_path("b.rs"), Syntax::Rust);
    assert_eq!(Syntax::of_path("b.go"), Syntax::Go);
    assert_eq!(Syntax::of_path("Makefile"), Syntax::Text);
    assert_eq!(Syntax::of_path("notes.md"), Syntax::Text);
}

#[test]
fn syntax_tags_round_trip() {
    for syntax in [
        Syntax::Script,
        Syntax::Python,
        Syntax::Rust,
        Syntax::Go,
        Syntax::Text,
    ] {
        assert_eq!(Syntax::from_tag(syntax.tag()), Some(syntax));
    }
    assert_eq!(Syntax::from_tag(0), None);
    assert_eq!(Syntax::from_tag(9), None);
}

#[test]
fn changes_three_unchanged_lines_apart_share_a_hunk_and_four_apart_do_not() {
    let old = map("a\nb\nc\nd\ne\nf\ng\nh\n");
    let three_apart = map("A\nb\nc\nd\nE\nf\ng\nh\n");
    let four_apart = map("A\nb\nc\nd\ne\nF\ng\nh\n");
    assert_eq!(Alignment::between(&old, &three_apart).hunks().len(), 1);
    assert_eq!(Alignment::between(&old, &four_apart).hunks().len(), 2);
}

#[test]
fn similarity_is_a_weighted_share_of_the_lines_two_files_hold_in_common() {
    let body: String = (0..20).map(|line| format!("statement {line}\n")).collect();
    let half: String = (0..10)
        .map(|line| format!("statement {line}\n"))
        .chain((10..20).map(|line| format!("different {line}\n")))
        .collect();
    assert_eq!(similarity_percent(&map(&body), &map(&body)), 100);
    let share = similarity_percent(&map(&body), &map(&half));
    assert!((40..=60).contains(&share), "{share}");
    assert_eq!(similarity_percent(&map(""), &map("")), 100);
}
