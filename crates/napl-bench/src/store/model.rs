use super::content;
use super::rng::Rng;

pub struct Section {
    pub heading: String,
    pub word: String,
    pub sentences: Vec<String>,
    pub items: Vec<Vec<String>>,
}

pub struct ModuleModel {
    pub name: String,
    pub title: String,
    pub sections: Vec<Section>,
    pub top: Vec<String>,
    pub next_id: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Rewrite,
    Extend,
    Patch,
    Shift,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::Rewrite => "rewrite",
            Kind::Extend => "extend",
            Kind::Patch => "patch",
            Kind::Shift => "shift",
        }
    }

    pub fn needs_affirmation(self) -> bool {
        self != Kind::Shift
    }
}

pub fn module_name(index: usize) -> String {
    format!("m{index:03}")
}

fn build_chunk(rng: &mut Rng, size: usize, word: &str, next_id: &mut u32) -> Vec<Vec<String>> {
    let mut items: Vec<Vec<String>> = Vec::new();
    let mut remaining = size;
    while remaining > 0 {
        let want = rng.between(3, 7).min(remaining);
        if want >= 3 {
            let id = *next_id;
            *next_id += 1;
            items.push(content::function_item(
                rng,
                &format!("{word}_{id}"),
                want - 2,
            ));
        } else {
            for _ in 0..want {
                let id = *next_id;
                *next_id += 1;
                items.push(content::constant_item(rng, id));
            }
        }
        remaining -= want;
    }
    items
}

fn unique_heading(rng: &mut Rng, taken: &[Section]) -> String {
    loop {
        let candidate = content::heading(rng);
        if taken.iter().all(|section| section.heading != candidate) {
            return candidate;
        }
    }
}

pub fn new_module(index: usize, covered_lines: usize, seed: u64) -> ModuleModel {
    let mut rng = Rng::stream(seed, u64::try_from(index).unwrap_or(0) + 1);
    let count = rng.between(3, 8);
    let title = content::title(&mut rng, index);
    let mut next_id: u32 = 1;
    let mut sections: Vec<Section> = Vec::with_capacity(count);
    for position in 0..count {
        let size = covered_lines / count + usize::from(position < covered_lines % count);
        let heading = unique_heading(&mut rng, &sections);
        let word = content::section_word(&mut rng);
        let sentences = (0..rng.between(1, 3))
            .map(|_| content::sentence(&mut rng))
            .collect();
        let items = build_chunk(&mut rng, size, &word, &mut next_id);
        sections.push(Section {
            heading,
            word,
            sentences,
            items,
        });
    }
    ModuleModel {
        name: module_name(index),
        title,
        sections,
        top: vec!["pub const REVISION: u32 = 0;".to_string()],
        next_id,
    }
}

impl ModuleModel {
    pub fn prompt_path(&self) -> String {
        format!("{0}/{0}.napl", self.name)
    }

    pub fn code_path(&self) -> String {
        format!("{0}/src/{0}.rs", self.name)
    }

    fn body_layout(&self) -> (Vec<String>, Vec<(usize, usize)>) {
        let mut lines = vec![format!("# {}", self.title), String::new()];
        let mut ranges = Vec::with_capacity(self.sections.len());
        for (position, section) in self.sections.iter().enumerate() {
            let start = lines.len() + 1;
            lines.push(format!("## {}", section.heading));
            lines.push(String::new());
            lines.extend(section.sentences.iter().cloned());
            ranges.push((start, lines.len()));
            if position + 1 < self.sections.len() {
                lines.push(String::new());
            }
        }
        (lines, ranges)
    }

    fn code_layout(&self) -> (Vec<String>, Vec<(usize, usize)>) {
        let mut lines = self.top.clone();
        let mut ranges = Vec::with_capacity(self.sections.len());
        for section in &self.sections {
            lines.push(String::new());
            let start = lines.len() + 1;
            for item in &section.items {
                lines.extend(item.iter().cloned());
            }
            ranges.push((start, lines.len()));
        }
        (lines, ranges)
    }

    pub fn render_prompt(&self) -> String {
        let (body, _) = self.body_layout();
        let mut text = format!(
            "---\nmodule: {0}\ndeps: []\nroots: [{0}]\ntargets: [rust]\n---\n",
            self.name
        );
        text.push_str(&body.join("\n"));
        text.push('\n');
        text
    }

    pub fn render_code(&self) -> String {
        let (lines, _) = self.code_layout();
        let mut text = lines.join("\n");
        text.push('\n');
        text
    }

    pub fn render_manifest(&self) -> String {
        format!(
            "[package]\nname = \"{}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            self.name
        )
    }

    pub fn render_map(&self) -> String {
        let (_, prompt) = self.body_layout();
        let (_, code) = self.code_layout();
        let mut text = format!(
            "module: \"{}\"\ntarget: \"rust\"\nstale: false\nentries:\n",
            self.name
        );
        for ((section, claim_prompt), claim_code) in self.sections.iter().zip(prompt).zip(code) {
            text.push_str(&format!(
                "  - promptLines: [{}, {}]\n    file: \"{}\"\n    lines: [{}, {}]\n    note: \"{}\"\n",
                claim_prompt.0,
                claim_prompt.1,
                self.code_path(),
                claim_code.0,
                claim_code.1,
                section.heading
            ));
        }
        text
    }

    pub fn covered_lines(&self) -> usize {
        let (_, ranges) = self.code_layout();
        ranges.iter().map(|(start, end)| end - start + 1).sum()
    }
}

#[cfg(test)]
impl ModuleModel {
    fn code_line_count(&self) -> usize {
        self.code_layout().0.len()
    }

    fn prompt_body_line_count(&self) -> usize {
        self.body_layout().0.len()
    }
}

pub fn choose_kind(rng: &mut Rng) -> Kind {
    match rng.below(100) {
        0..=34 => Kind::Rewrite,
        35..=64 => Kind::Extend,
        65..=84 => Kind::Patch,
        _ => Kind::Shift,
    }
}

fn rewrite_item(rng: &mut Rng, item: &mut Vec<String>) {
    let before = item.clone();
    while *item == before {
        if before.len() >= 3 {
            let body = content::function_body(rng, before.len() - 2);
            let mut next = vec![before[0].clone()];
            next.extend(body);
            next.push(before[before.len() - 1].clone());
            *item = next;
        } else {
            let prefix = before[0]
                .split(" = ")
                .next()
                .unwrap_or("pub const C0: u64")
                .to_string();
            *item = vec![format!("{prefix} = {};", content::constant(rng))];
        }
    }
}

fn rewrite_sentence(rng: &mut Rng, section: &mut Section) {
    let at = rng.below(section.sentences.len());
    let before = section.sentences[at].clone();
    while section.sentences[at] == before {
        section.sentences[at] = content::sentence(rng);
    }
}

pub fn amend(model: &mut ModuleModel, kind: Kind, rng: &mut Rng) {
    let which = rng.below(model.sections.len());
    match kind {
        Kind::Rewrite => {
            let section = &mut model.sections[which];
            rewrite_sentence(rng, section);
            let at = rng.below(section.items.len());
            rewrite_item(rng, &mut section.items[at]);
        }
        Kind::Extend => {
            let id = model.next_id;
            model.next_id += 1;
            let section = &mut model.sections[which];
            section.sentences.push(content::sentence(rng));
            let body = rng.between(1, 4);
            let name = format!("{}_{id}", section.word);
            section.items.push(content::function_item(rng, &name, body));
        }
        Kind::Patch => {
            let section = &mut model.sections[which];
            let at = rng.below(section.items.len());
            rewrite_item(rng, &mut section.items[at]);
        }
        Kind::Shift => {
            let first = model.next_id;
            model.next_id += 2;
            let lines = [first, first + 1].map(|id| {
                let revision = rng.between(1, 999);
                format!("pub const REVISION_{id}: u32 = {revision};")
            });
            model.top.splice(0..0, lines);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(index: usize, lines: usize) -> ModuleModel {
        new_module(index, lines, 17)
    }

    #[test]
    fn covered_lines_equal_the_request_exactly_for_every_size() {
        for lines in [50, 51, 99, 250, 399, 400] {
            assert_eq!(sample(3, lines).covered_lines(), lines);
        }
    }

    #[test]
    fn a_module_has_three_to_eight_sections_and_the_claims_tile_its_files() {
        for index in 0..40 {
            let model = sample(index, 120);
            assert!((3..=8).contains(&model.sections.len()));
            let (body, prompt) = model.body_layout();
            let (code, ranges) = model.code_layout();
            assert_eq!(prompt.len(), model.sections.len());
            assert_eq!(ranges.len(), model.sections.len());
            for pair in prompt.windows(2) {
                assert!(pair[0].1 < pair[1].0);
            }
            for pair in ranges.windows(2) {
                assert!(pair[0].1 < pair[1].0);
            }
            assert!(prompt
                .iter()
                .all(|(start, end)| *start >= 1 && end <= &body.len()));
            assert!(ranges
                .iter()
                .all(|(start, end)| *start >= 1 && end <= &code.len()));
        }
    }

    #[test]
    fn the_prompt_and_the_map_line_up_with_the_layout() {
        let model = sample(1, 80);
        let prompt = model.render_prompt();
        assert!(prompt.starts_with(
            "---\nmodule: m001\ndeps: []\nroots: [m001]\ntargets: [rust]\n---\n# Module 1"
        ));
        assert!(prompt.ends_with(".\n"));
        let body_lines = prompt.trim_end_matches('\n').split('\n').count() - 6;
        assert_eq!(body_lines, model.prompt_body_line_count());
        let map = model.render_map();
        assert_eq!(
            map.matches("  - promptLines: [").count(),
            model.sections.len()
        );
        assert!(map.contains("file: \"m001/src/m001.rs\""));
        assert_eq!(
            model.code_line_count(),
            model
                .render_code()
                .trim_end_matches('\n')
                .split('\n')
                .count()
        );
    }

    #[test]
    fn the_same_seed_and_index_give_the_same_module_and_other_seeds_differ() {
        assert_eq!(
            new_module(5, 100, 1).render_code(),
            new_module(5, 100, 1).render_code()
        );
        assert_eq!(
            new_module(5, 100, 1).render_prompt(),
            new_module(5, 100, 1).render_prompt()
        );
        assert_ne!(
            new_module(5, 100, 1).render_code(),
            new_module(5, 100, 2).render_code()
        );
        assert_ne!(
            new_module(5, 100, 1).render_code(),
            new_module(6, 100, 1).render_code()
        );
    }

    #[test]
    fn headings_are_unique_inside_a_module() {
        for index in 0..30 {
            let model = sample(index, 100);
            let mut headings: Vec<&str> = model
                .sections
                .iter()
                .map(|section| section.heading.as_str())
                .collect();
            headings.sort_unstable();
            headings.dedup();
            assert_eq!(headings.len(), model.sections.len());
        }
    }

    #[test]
    fn every_amendment_changes_the_rendering_and_keeps_the_claim_count() {
        for kind in [Kind::Rewrite, Kind::Extend, Kind::Patch, Kind::Shift] {
            let mut model = sample(2, 90);
            let claims = model.sections.len();
            let code = model.render_code();
            let prompt = model.render_prompt();
            amend(&mut model, kind, &mut Rng::new(31));
            assert_eq!(model.sections.len(), claims);
            assert!(
                model.render_code() != code || model.render_prompt() != prompt,
                "{}",
                kind.label()
            );
            assert_eq!(model.render_map().matches("promptLines").count(), claims);
        }
    }

    #[test]
    fn rewrite_and_patch_keep_every_line_count_extend_and_shift_grow() {
        let mut model = sample(4, 90);
        let (code, prompt) = (model.code_line_count(), model.prompt_body_line_count());
        amend(&mut model, Kind::Rewrite, &mut Rng::new(1));
        amend(&mut model, Kind::Patch, &mut Rng::new(2));
        assert_eq!(
            (model.code_line_count(), model.prompt_body_line_count()),
            (code, prompt)
        );
        amend(&mut model, Kind::Shift, &mut Rng::new(3));
        assert_eq!(model.code_line_count(), code + 2);
        assert_eq!(model.prompt_body_line_count(), prompt);
        amend(&mut model, Kind::Extend, &mut Rng::new(4));
        assert_eq!(model.prompt_body_line_count(), prompt + 1);
        assert!(model.code_line_count() > code + 2);
    }

    #[test]
    fn a_shift_moves_every_claim_down_by_exactly_the_lines_it_inserted() {
        let mut model = sample(6, 90);
        let (_, before) = model.code_layout();
        amend(&mut model, Kind::Shift, &mut Rng::new(9));
        let (_, after) = model.code_layout();
        for (old, new) in before.iter().zip(after.iter()) {
            assert_eq!((new.0 - old.0, new.1 - old.1), (2, 2));
        }
    }

    #[test]
    fn kinds_are_chosen_in_their_stated_proportions() {
        let mut rng = Rng::new(77);
        let mut counts = [0usize; 4];
        for _ in 0..4000 {
            match choose_kind(&mut rng) {
                Kind::Rewrite => counts[0] += 1,
                Kind::Extend => counts[1] += 1,
                Kind::Patch => counts[2] += 1,
                Kind::Shift => counts[3] += 1,
            }
        }
        assert!(counts[0] > 1200 && counts[0] < 1600);
        assert!(counts[1] > 1000 && counts[1] < 1400);
        assert!(counts[2] > 650 && counts[2] < 950);
        assert!(counts[3] > 450 && counts[3] < 750);
        assert!(!Kind::Shift.needs_affirmation());
        assert!(Kind::Extend.needs_affirmation());
    }

    #[test]
    fn rewriting_a_constant_item_changes_its_value_and_keeps_its_name() {
        let mut item = vec!["pub const C7: u64 = 0x0000000000000001;".to_string()];
        rewrite_item(&mut Rng::new(12), &mut item);
        assert_eq!(item.len(), 1);
        assert!(item[0].starts_with("pub const C7: u64 = 0x"));
        assert_ne!(item[0], "pub const C7: u64 = 0x0000000000000001;");
    }
}
