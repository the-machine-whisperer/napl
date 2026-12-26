//! Where a semantic body line sits in its prompt file.
//!
//! Attribution and the canonical document speak semantic body lines: the body
//! after the frontmatter with every docs fence cut out. An editor counts the
//! lines of the file, so anything reported to one goes through this mapping.

use crate::directive::split_docs;
use crate::source::normalize_body;

/// The mapping of one prompt file's semantic lines to its file lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BodyLines {
    frontmatter: u32,
    kept: Vec<u32>,
}

impl BodyLines {
    /// The mapping of a prompt's text. A body whose fences do not split maps
    /// every line after the frontmatter to itself.
    pub fn of(text: &str) -> BodyLines {
        let unified = text.replace("\r\n", "\n").replace('\r', "\n");
        let frontmatter = frontmatter_height(&unified);
        let body: String = unified
            .split_inclusive('\n')
            .skip(frontmatter as usize)
            .collect();
        let physical = normalize_body(&body);
        let kept = split_docs(&physical).map_or_else(
            |_| (1..=physical.lines().count() as u32).collect(),
            |split| split.kept,
        );
        BodyLines { frontmatter, kept }
    }

    /// The 1-based file line of a 1-based semantic body line. A line past the
    /// body keeps its distance from the last one.
    pub fn file_line(&self, body_line: u32) -> u32 {
        let index = body_line.saturating_sub(1) as usize;
        let physical = self.kept.get(index).copied().unwrap_or_else(|| {
            let past = body_line.saturating_sub(self.kept.len() as u32);
            self.kept.last().copied().unwrap_or(0) + past
        });
        self.frontmatter + physical
    }

    /// The semantic body line a file line is, or `None` when the line is in the
    /// frontmatter or in a docs fence.
    pub fn body_line(&self, file_line: u32) -> Option<u32> {
        let physical = file_line.checked_sub(self.frontmatter)?;
        self.kept
            .binary_search(&physical)
            .ok()
            .map(|index| index as u32 + 1)
    }
}

fn frontmatter_height(text: &str) -> u32 {
    let mut fences = 0;
    for (index, line) in text.split('\n').enumerate() {
        if line == "---" {
            fences += 1;
            if fences == 2 {
                return index as u32 + 1;
            }
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROMPT: &str = "---\nmodule: m\n---\n:::docs\n# Title\n\nProse.\n:::\n\nOne.\n\nTwo.\n";

    #[test]
    fn a_docs_fence_is_counted_in_file_lines_and_in_no_body_line() {
        let lines = BodyLines::of(PROMPT);
        assert_eq!(lines.file_line(1), 10);
        assert_eq!(lines.file_line(3), 12);
        assert_eq!(lines.body_line(10), Some(1));
        assert_eq!(lines.body_line(12), Some(3));
        assert_eq!(lines.body_line(5), None);
        assert_eq!(lines.body_line(2), None);
    }
}
