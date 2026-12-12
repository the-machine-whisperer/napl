use super::rng::Rng;

const SUBJECTS: [&str; 24] = [
    "ledger",
    "scheduler",
    "registry",
    "renderer",
    "importer",
    "exporter",
    "resolver",
    "indexer",
    "validator",
    "dispatcher",
    "tokenizer",
    "planner",
    "cache",
    "router",
    "encoder",
    "decoder",
    "tracker",
    "mapper",
    "reducer",
    "watcher",
    "builder",
    "loader",
    "balancer",
    "collector",
];

const MODALS: [&str; 6] = [
    "must",
    "should",
    "will",
    "never fails to",
    "always",
    "is expected to",
];

const VERBS: [&str; 16] = [
    "record", "reject", "forward", "merge", "retire", "refresh", "verify", "collect", "report",
    "split", "pin", "replay", "advance", "release", "rank", "seal",
];

const OBJECTS: [&str; 16] = [
    "pending entry",
    "stale record",
    "incoming batch",
    "named handle",
    "ordered window",
    "shared lease",
    "partial result",
    "pinned revision",
    "open session",
    "queued request",
    "derived value",
    "cold segment",
    "retry budget",
    "quota counter",
    "audit trail",
    "owner token",
];

const TAILS: [&str; 12] = [
    "before the next cycle starts",
    "once every dependent has settled",
    "without blocking the caller",
    "and says so in the log",
    "unless the owner asks otherwise",
    "even when the input arrives twice",
    "in the order it was received",
    "and leaves the original untouched",
    "when the limit is reached",
    "after a quiet period",
    "and keeps the count honest",
    "so the next reader sees one answer",
];

const ADJECTIVES: [&str; 12] = [
    "Careful", "Steady", "Plain", "Lazy", "Strict", "Quiet", "Eager", "Narrow", "Open", "Bounded",
    "Stable", "Honest",
];

const NOUNS: [&str; 12] = [
    "intake",
    "handoff",
    "cleanup",
    "lookup",
    "rollover",
    "backoff",
    "checkpoint",
    "fallback",
    "pairing",
    "sweep",
    "ordering",
    "budget",
];

pub fn sentence(rng: &mut Rng) -> String {
    format!(
        "The {} {} {} the {} {}.",
        rng.pick(&SUBJECTS),
        rng.pick(&MODALS),
        rng.pick(&VERBS),
        rng.pick(&OBJECTS),
        rng.pick(&TAILS)
    )
}

pub fn heading(rng: &mut Rng) -> String {
    format!("{} {}", rng.pick(&ADJECTIVES), rng.pick(&NOUNS))
}

pub fn title(rng: &mut Rng, index: usize) -> String {
    format!(
        "Module {index}: the {} {}",
        rng.pick(&SUBJECTS),
        rng.pick(&NOUNS)
    )
}

pub fn section_word(rng: &mut Rng) -> String {
    rng.pick(&NOUNS).to_string()
}

pub fn constant(rng: &mut Rng) -> String {
    format!("0x{:016x}", rng.draw())
}

fn expression(rng: &mut Rng, previous: &str) -> String {
    match rng.below(5) {
        0 => format!("{previous}.wrapping_mul({})", constant(rng)),
        1 => format!("{previous}.rotate_left({})", rng.between(1, 31)),
        2 => format!("{previous} ^ {}", constant(rng)),
        3 => format!("{previous}.wrapping_add({})", constant(rng)),
        _ => format!("{previous} >> {}", rng.between(1, 31)),
    }
}

pub fn function_body(rng: &mut Rng, lines: usize) -> Vec<String> {
    let mut body: Vec<String> = Vec::with_capacity(lines);
    let mut previous = "input".to_string();
    for step in 1..lines {
        let name = format!("v{step}");
        body.push(format!("    let {name} = {};", expression(rng, &previous)));
        previous = name;
    }
    body.push(format!("    {}", expression(rng, &previous)));
    body
}

pub fn function_item(rng: &mut Rng, name: &str, body_lines: usize) -> Vec<String> {
    let mut item = vec![format!("pub fn {name}(input: u64) -> u64 {{")];
    item.extend(function_body(rng, body_lines));
    item.push("}".to_string());
    item
}

pub fn constant_item(rng: &mut Rng, id: u32) -> Vec<String> {
    vec![format!("pub const C{id}: u64 = {};", constant(rng))]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sentence_is_one_line_ending_in_a_period() {
        let mut rng = Rng::new(3);
        for _ in 0..50 {
            let text = sentence(&mut rng);
            assert!(text.starts_with("The "));
            assert!(text.ends_with('.'));
            assert!(!text.contains('\n'));
        }
    }

    #[test]
    fn a_function_item_has_header_body_and_closing_brace() {
        let mut rng = Rng::new(4);
        for body in 1..=6 {
            let item = function_item(&mut rng, "f_one", body);
            assert_eq!(item.len(), body + 2);
            assert_eq!(item[0], "pub fn f_one(input: u64) -> u64 {");
            assert_eq!(item[item.len() - 1], "}");
            assert!(item[1..item.len() - 1]
                .iter()
                .all(|line| line.starts_with("    ")));
        }
    }

    #[test]
    fn the_last_body_line_is_a_tail_expression_and_the_rest_are_bindings() {
        let mut rng = Rng::new(5);
        let body = function_body(&mut rng, 4);
        assert!(body[..3]
            .iter()
            .all(|line| line.trim_start().starts_with("let v") && line.ends_with(';')));
        assert!(!body[3].ends_with(';'));
    }

    #[test]
    fn a_constant_item_is_one_line() {
        let mut rng = Rng::new(6);
        let item = constant_item(&mut rng, 9);
        assert_eq!(item.len(), 1);
        assert!(item[0].starts_with("pub const C9: u64 = 0x"));
    }

    #[test]
    fn the_same_stream_gives_the_same_text() {
        let first = sentence(&mut Rng::new(8));
        let second = sentence(&mut Rng::new(8));
        assert_eq!(first, second);
        assert_eq!(heading(&mut Rng::new(8)), heading(&mut Rng::new(8)));
        assert_eq!(title(&mut Rng::new(8), 3), title(&mut Rng::new(8), 3));
        assert_eq!(
            section_word(&mut Rng::new(8)),
            section_word(&mut Rng::new(8))
        );
    }
}
