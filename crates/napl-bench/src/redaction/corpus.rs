use super::rng::Rng;
use super::template::Template;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs;
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Tier {
    High,
    Medium,
    Pii,
    Clean,
}

impl Tier {
    pub fn parse(label: &str) -> Option<Tier> {
        match label {
            "high" => Some(Tier::High),
            "medium" => Some(Tier::Medium),
            "pii" => Some(Tier::Pii),
            "clean" => Some(Tier::Clean),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Tier::High => "high",
            Tier::Medium => "medium",
            Tier::Pii => "pii",
            Tier::Clean => "clean",
        }
    }
}

#[derive(Debug)]
pub struct Class {
    pub name: String,
    pub tier: Tier,
    pub count: usize,
    pub template: Template,
    pub multiline: bool,
}

#[derive(Debug)]
pub struct Item {
    pub id: usize,
    pub tier: Tier,
    pub class: String,
    pub text: String,
}

#[derive(Debug)]
pub struct SourceSentence {
    pub src: String,
    pub line: usize,
    pub text: String,
}

#[derive(Debug)]
pub struct Amendments {
    pub substitute: bool,
    pub source_rev: String,
    pub planted_count: usize,
    pub sentences: Vec<SourceSentence>,
}

#[derive(Debug)]
pub struct Planted {
    pub class: String,
    pub secret: String,
    pub start: usize,
    pub end: usize,
}

#[derive(Debug)]
pub struct Sentence {
    pub id: usize,
    pub text: String,
    pub planted: Option<Planted>,
}

#[derive(Debug)]
pub struct Corpus {
    pub classes: Vec<Class>,
    pub amendments: Amendments,
    pub seed: u64,
}

pub struct Generated {
    pub items: Vec<Item>,
    pub sentences: Vec<Sentence>,
}

#[cfg(test)]
pub fn fixture_dir() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/redaction")
}

const CLASS_KEYS: [&str; 4] = ["class", "tier", "count", "template"];

const AMENDMENT_KEYS: [&str; 4] = ["substitute", "source_rev", "planted", "sentences"];

const SENTENCE_KEYS: [&str; 3] = ["src", "line", "text"];

fn as_object<'a>(value: &'a Value, what: &str) -> Result<&'a Map<String, Value>, String> {
    value
        .as_object()
        .ok_or_else(|| format!("{what} must be an object"))
}

fn exact_keys(object: &Map<String, Value>, keys: &[&str], what: &str) -> Result<(), String> {
    let mut found: Vec<&str> = object.keys().map(String::as_str).collect();
    let mut expected = keys.to_vec();
    found.sort_unstable();
    expected.sort_unstable();
    if found == expected {
        Ok(())
    } else {
        Err(format!(
            "{what} must have exactly the keys {}",
            keys.join(", ")
        ))
    }
}

fn text_field<'a>(
    object: &'a Map<String, Value>,
    key: &str,
    what: &str,
) -> Result<&'a str, String> {
    object
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{what}.{key} must be a string"))
}

fn count_field(object: &Map<String, Value>, key: &str, what: &str) -> Result<usize, String> {
    object
        .get(key)
        .and_then(Value::as_u64)
        .and_then(|count| usize::try_from(count).ok())
        .ok_or_else(|| format!("{what}.{key} must be a non-negative integer"))
}

fn valid_class_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn parse_class(entry: &Value, index: usize) -> Result<Class, String> {
    let what = format!("classes[{index}]");
    let object = as_object(entry, &what)?;
    exact_keys(object, &CLASS_KEYS, &what)?;
    let name = text_field(object, "class", &what)?;
    if !valid_class_name(name) {
        return Err(format!(
            "{what}.class `{name}` must be lowercase kebab-case"
        ));
    }
    let tier_label = text_field(object, "tier", &what)?;
    let tier = Tier::parse(tier_label)
        .ok_or_else(|| format!("{what}.tier `{tier_label}` is not high, medium, pii or clean"))?;
    let count = count_field(object, "count", &what)?;
    if count == 0 {
        return Err(format!("{what}.count must be at least 1"));
    }
    let source = text_field(object, "template", &what)?;
    let template = Template::parse(source).map_err(|reason| format!("class `{name}`: {reason}"))?;
    Ok(Class {
        name: name.to_string(),
        tier,
        count,
        template,
        multiline: source.contains('\n'),
    })
}

pub fn parse_classes(text: &str) -> Result<Vec<Class>, String> {
    let value: Value =
        serde_json::from_str(text).map_err(|error| format!("classes.json is not JSON: {error}"))?;
    let entries = value
        .as_array()
        .ok_or_else(|| "classes.json must be an array".to_string())?;
    let classes = entries
        .iter()
        .enumerate()
        .map(|(index, entry)| parse_class(entry, index))
        .collect::<Result<Vec<Class>, String>>()?;
    let mut names = HashSet::new();
    match classes
        .iter()
        .find(|class| !names.insert(class.name.as_str()))
    {
        Some(duplicate) => Err(format!("class `{}` appears twice", duplicate.name)),
        None => Ok(classes),
    }
}

fn parse_sentence(entry: &Value, index: usize) -> Result<SourceSentence, String> {
    let what = format!("sentences[{index}]");
    let object = as_object(entry, &what)?;
    exact_keys(object, &SENTENCE_KEYS, &what)?;
    Ok(SourceSentence {
        src: text_field(object, "src", &what)?.to_string(),
        line: count_field(object, "line", &what)?,
        text: text_field(object, "text", &what)?.to_string(),
    })
}

pub fn parse_amendments(text: &str) -> Result<Amendments, String> {
    let value: Value = serde_json::from_str(text)
        .map_err(|error| format!("amendments.json is not JSON: {error}"))?;
    let object = as_object(&value, "amendments.json")?;
    exact_keys(object, &AMENDMENT_KEYS, "amendments.json")?;
    let substitute = object
        .get("substitute")
        .and_then(Value::as_bool)
        .ok_or_else(|| "amendments.json.substitute must be a boolean".to_string())?;
    let sentences = object
        .get("sentences")
        .and_then(Value::as_array)
        .ok_or_else(|| "amendments.json.sentences must be an array".to_string())?
        .iter()
        .enumerate()
        .map(|(index, entry)| parse_sentence(entry, index))
        .collect::<Result<Vec<SourceSentence>, String>>()?;
    Ok(Amendments {
        substitute,
        source_rev: text_field(object, "source_rev", "amendments.json")?.to_string(),
        planted_count: count_field(object, "planted", "amendments.json")?,
        sentences,
    })
}

pub fn parse_seed(text: &str) -> Result<u64, String> {
    let value: Value =
        serde_json::from_str(text).map_err(|error| format!("seed.json is not JSON: {error}"))?;
    let object = as_object(&value, "seed.json")?;
    exact_keys(object, &["seed"], "seed.json")?;
    object
        .get("seed")
        .and_then(Value::as_u64)
        .ok_or_else(|| "seed.json.seed must be a non-negative integer".to_string())
}

fn read_file(dir: &Path, name: &str) -> Result<String, String> {
    let path = dir.join(name);
    fs::read_to_string(&path).map_err(|error| format!("cannot read {}: {error}", path.display()))
}

pub fn load_classes(dir: &Path) -> Result<Vec<Class>, String> {
    parse_classes(&read_file(dir, "classes.json")?)
}

pub fn load(dir: &Path, seed_override: Option<u64>) -> Result<Corpus, String> {
    let classes = load_classes(dir)?;
    let amendments = parse_amendments(&read_file(dir, "amendments.json")?)?;
    let seed = match seed_override {
        Some(seed) => seed,
        None => parse_seed(&read_file(dir, "seed.json")?)?,
    };
    Ok(Corpus {
        classes,
        amendments,
        seed,
    })
}

pub fn generate_items(classes: &[Class], seed: u64) -> Result<Vec<Item>, String> {
    let sensitive: Vec<&Template> = classes
        .iter()
        .filter(|class| class.tier != Tier::Clean)
        .map(|class| &class.template)
        .collect();
    let mut items = Vec::new();
    for class in classes {
        let mut rng = Rng::for_stream(seed, &class.name);
        let mut seen = HashSet::new();
        let mut attempts = 0;
        let mut produced = 0;
        while produced < class.count {
            attempts += 1;
            if attempts > class.count * 50 + 100 {
                return Err(format!(
                    "class `{}` cannot produce {} distinct items",
                    class.name, class.count
                ));
            }
            let text = class.template.generate(&mut rng);
            let flagged = class.tier == Tier::Clean
                && sensitive.iter().any(|template| template.is_found_in(&text));
            if flagged || !seen.insert(text.clone()) {
                continue;
            }
            items.push(Item {
                id: items.len(),
                tier: class.tier,
                class: class.name.clone(),
                text,
            });
            produced += 1;
        }
    }
    Ok(items)
}

fn wrap_secret(sentence: &str, secret: &str, variant: usize) -> (String, usize, usize) {
    let (before, after) = match variant {
        0 => (
            format!("{sentence} Use "),
            " for the staging environment.".to_string(),
        ),
        1 => (format!("{sentence} (for example "), ")".to_string()),
        2 => (
            "For the first run set ".to_string(),
            format!(", then: {sentence}"),
        ),
        _ => (
            format!("{sentence} The reviewer pasted "),
            " here by mistake.".to_string(),
        ),
    };
    let start = before.len();
    (
        format!("{before}{secret}{after}"),
        start,
        start + secret.len(),
    )
}

pub fn plant(
    classes: &[Class],
    amendments: &Amendments,
    seed: u64,
) -> Result<Vec<Sentence>, String> {
    let candidates: Vec<&Class> = classes
        .iter()
        .filter(|class| class.tier == Tier::High && !class.multiline)
        .collect();
    if amendments.planted_count > candidates.len()
        || amendments.planted_count > amendments.sentences.len()
    {
        return Err(format!(
            "cannot plant {} distinct secrets: {} single-line high classes, {} sentences",
            amendments.planted_count,
            candidates.len(),
            amendments.sentences.len()
        ));
    }
    let mut rng = Rng::for_stream(seed, "amendments");
    let mut positions: Vec<usize> = (0..amendments.sentences.len()).collect();
    rng.shuffle(&mut positions);
    let mut order: Vec<usize> = (0..candidates.len()).collect();
    rng.shuffle(&mut order);
    let chosen: Vec<(usize, usize)> = positions
        .into_iter()
        .zip(order)
        .take(amendments.planted_count)
        .collect();
    let sentences = amendments
        .sentences
        .iter()
        .enumerate()
        .map(|(index, source)| {
            let slot = chosen.iter().find(|(position, _)| *position == index);
            match slot {
                None => Sentence {
                    id: index,
                    text: source.text.clone(),
                    planted: None,
                },
                Some((_, candidate)) => {
                    let class = candidates[*candidate];
                    let mut local = Rng::for_stream(seed, &format!("amendment-{index}"));
                    let secret = class.template.generate(&mut local);
                    let (text, start, end) = wrap_secret(&source.text, &secret, local.below(4));
                    Sentence {
                        id: index,
                        text,
                        planted: Some(Planted {
                            class: class.name.clone(),
                            secret,
                            start,
                            end,
                        }),
                    }
                }
            }
        })
        .collect();
    Ok(sentences)
}

pub fn generate(corpus: &Corpus) -> Result<Generated, String> {
    let items = generate_items(&corpus.classes, corpus.seed)?;
    let sentences = plant(&corpus.classes, &corpus.amendments, corpus.seed)?;
    Ok(Generated { items, sentences })
}

pub fn fingerprint(generated: &Generated) -> String {
    let mut hasher = Sha256::new();
    for item in &generated.items {
        hasher.update(format!(
            "item\t{}\t{}\t{}\t{}\n",
            item.id,
            item.tier.label(),
            item.class,
            item.text
        ));
    }
    for sentence in &generated.sentences {
        let span = sentence
            .planted
            .as_ref()
            .map_or_else(String::new, |planted| {
                format!("{}-{}", planted.start, planted.end)
            });
        hasher.update(format!(
            "sentence\t{}\t{}\t{}\n",
            sentence.id, span, sentence.text
        ));
    }
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tiny_classes() -> Vec<Class> {
        parse_classes(
            r#"[
                {"class": "aa", "tier": "high", "count": 5, "template": "key_{alnum:12}"},
                {"class": "bb", "tier": "high", "count": 4, "template": "tok-{hex:10}"},
                {"class": "cc", "tier": "clean", "count": 6, "template": "word {lower:5-8}"}
            ]"#,
        )
        .unwrap()
    }

    fn tiny_amendments(sentences: usize, planted: usize) -> Amendments {
        Amendments {
            substitute: true,
            source_rev: "abc1234".to_string(),
            planted_count: planted,
            sentences: (0..sentences)
                .map(|index| SourceSentence {
                    src: "x.napl".to_string(),
                    line: index,
                    text: format!("Sentence number {index} says things."),
                })
                .collect(),
        }
    }

    #[test]
    fn classes_parse_with_their_tier_and_count() {
        let classes = tiny_classes();
        assert_eq!(classes.len(), 3);
        assert_eq!((classes[0].tier, classes[0].count), (Tier::High, 5));
        assert_eq!(classes[2].tier, Tier::Clean);
    }

    #[test]
    fn a_class_file_with_a_wrong_shape_is_rejected() {
        let cases = [
            "{}",
            "[1]",
            r#"[{"class": "a", "tier": "high", "count": 1}]"#,
            r#"[{"class": "a", "tier": "high", "count": 1, "template": "x{digits:2}", "extra": 1}]"#,
            r#"[{"class": "A", "tier": "high", "count": 1, "template": "x"}]"#,
            r#"[{"class": "a", "tier": "loud", "count": 1, "template": "x"}]"#,
            r#"[{"class": "a", "tier": "high", "count": 0, "template": "x"}]"#,
            r#"[{"class": "a", "tier": "high", "count": 1, "template": "x{bad:2}"}]"#,
            r#"[{"class": "a", "tier": "high", "count": 1, "template": "x"},{"class": "a", "tier": "pii", "count": 1, "template": "y"}]"#,
        ];
        for case in cases {
            assert!(parse_classes(case).is_err(), "{case}");
        }
    }

    #[test]
    fn generation_is_deterministic_and_seed_sensitive() {
        let classes = tiny_classes();
        let first = generate_items(&classes, 9).unwrap();
        let again = generate_items(&classes, 9).unwrap();
        let other = generate_items(&classes, 10).unwrap();
        let texts = |items: &[Item]| {
            items
                .iter()
                .map(|item| item.text.clone())
                .collect::<Vec<String>>()
        };
        assert_eq!(texts(&first), texts(&again));
        assert_ne!(texts(&first), texts(&other));
        assert_eq!(first.len(), 15);
    }

    #[test]
    fn a_class_keeps_its_items_when_another_class_changes() {
        let mut classes = tiny_classes();
        let before = generate_items(&classes, 9).unwrap();
        classes.remove(0);
        let after = generate_items(&classes, 9).unwrap();
        let class_texts = |items: &[Item], class: &str| {
            items
                .iter()
                .filter(|item| item.class == class)
                .map(|item| item.text.clone())
                .collect::<Vec<String>>()
        };
        assert_eq!(class_texts(&before, "bb"), class_texts(&after, "bb"));
    }

    #[test]
    fn items_of_a_class_are_distinct_and_numbered_in_order() {
        let items = generate_items(&tiny_classes(), 3).unwrap();
        let unique: HashSet<&String> = items.iter().map(|item| &item.text).collect();
        assert_eq!(unique.len(), items.len());
        assert!(items
            .iter()
            .enumerate()
            .all(|(index, item)| item.id == index));
    }

    #[test]
    fn a_class_that_cannot_make_enough_distinct_items_is_an_error() {
        let classes = parse_classes(
            r#"[{"class": "a", "tier": "high", "count": 50, "template": "same_{digits:1}"}]"#,
        )
        .unwrap();
        assert!(generate_items(&classes, 1).is_err());
    }

    #[test]
    fn clean_items_never_match_a_sensitive_template() {
        let classes = parse_classes(
            r#"[
                {"class": "bad", "tier": "high", "count": 3, "template": "k_{digits:2}"},
                {"class": "word", "tier": "clean", "count": 20, "template": "{pick:k_,m_}{digits:2}"}
            ]"#,
        )
        .unwrap();
        let items = generate_items(&classes, 4).unwrap();
        assert!(items
            .iter()
            .filter(|item| item.tier == Tier::Clean)
            .all(|item| item.text.starts_with("m_")));
    }

    #[test]
    fn planting_hides_each_secret_at_its_recorded_span() {
        let classes = tiny_classes();
        let amendments = tiny_amendments(40, 2);
        let sentences = plant(&classes, &amendments, 5).unwrap();
        let planted: Vec<&Sentence> = sentences
            .iter()
            .filter(|sentence| sentence.planted.is_some())
            .collect();
        assert_eq!(planted.len(), 2);
        for sentence in planted {
            let info = sentence.planted.as_ref().unwrap();
            assert_eq!(&sentence.text[info.start..info.end], info.secret);
        }
        assert_eq!(sentences.len(), 40);
    }

    #[test]
    fn planting_uses_distinct_classes_and_refuses_more_than_it_has() {
        let classes = tiny_classes();
        let sentences = plant(&classes, &tiny_amendments(10, 2), 1).unwrap();
        let names: HashSet<String> = sentences
            .iter()
            .filter_map(|s| s.planted.as_ref().map(|p| p.class.clone()))
            .collect();
        assert_eq!(names.len(), 2);
        assert!(plant(&classes, &tiny_amendments(10, 3), 1).is_err());
        assert!(plant(&classes, &tiny_amendments(1, 2), 1).is_err());
    }

    #[test]
    fn planting_skips_multi_line_classes() {
        let classes = parse_classes(
            r#"[
                {"class": "block", "tier": "high", "count": 1, "template": "a\n{hex:8}\nb"},
                {"class": "line", "tier": "high", "count": 1, "template": "tok_{hex:8}"}
            ]"#,
        )
        .unwrap();
        let sentences = plant(&classes, &tiny_amendments(5, 1), 2).unwrap();
        let class = sentences
            .iter()
            .find_map(|s| s.planted.as_ref().map(|p| p.class.clone()))
            .unwrap();
        assert_eq!(class, "line");
        assert!(plant(&classes, &tiny_amendments(5, 2), 2).is_err());
    }

    #[test]
    fn amendments_and_seed_files_are_validated() {
        let good = r#"{"substitute": true, "source_rev": "4cda05c", "planted": 1, "sentences": [{"src": "a.napl", "line": 3, "text": "Hi."}]}"#;
        assert_eq!(parse_amendments(good).unwrap().sentences.len(), 1);
        assert!(parse_amendments(r#"{"substitute": true}"#).is_err());
        assert!(parse_amendments("[]").is_err());
        assert_eq!(parse_seed(r#"{"seed": 12}"#), Ok(12));
        assert!(parse_seed(r#"{"seed": -1}"#).is_err());
        assert!(parse_seed(r#"{"seed": 1, "x": 2}"#).is_err());
    }

    #[test]
    fn the_fingerprint_follows_the_content() {
        let corpus = Corpus {
            classes: tiny_classes(),
            amendments: tiny_amendments(10, 1),
            seed: 4,
        };
        let first = generate(&corpus).unwrap();
        let again = generate(&corpus).unwrap();
        let other = generate(&Corpus { seed: 5, ..corpus }).unwrap();
        assert_eq!(fingerprint(&first), fingerprint(&again));
        assert_ne!(fingerprint(&first), fingerprint(&other));
        assert_eq!(fingerprint(&first).len(), 64);
    }

    #[test]
    fn the_committed_fixture_loads() {
        let corpus = load(&fixture_dir(), None).unwrap();
        assert!(corpus.classes.len() >= 25);
        assert!(corpus.amendments.substitute);
    }
}
