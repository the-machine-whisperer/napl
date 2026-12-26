#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefKind {
    Branch,
    Proposal,
    Conflict,
}

const BRANCH_MAX: usize = 200;
const ID_MAX: usize = 128;

fn branch_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'/' | b'-')
}

fn id_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')
}

fn branch_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= BRANCH_MAX
        && !name.contains("..")
        && !name.ends_with('/')
        && name.bytes().all(branch_char)
}

fn id_ok(id: &str) -> bool {
    !id.is_empty() && id.len() <= ID_MAX && id.bytes().all(id_char)
}

pub fn parse_ref(name: &str) -> Option<RefKind> {
    if let Some(rest) = name.strip_prefix("branches/") {
        return branch_name_ok(rest).then_some(RefKind::Branch);
    }
    if let Some(rest) = name.strip_prefix("proposals/") {
        return id_ok(rest).then_some(RefKind::Proposal);
    }
    if let Some(rest) = name.strip_prefix("conflicts/") {
        return id_ok(rest).then_some(RefKind::Conflict);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_three_ref_families_parse() {
        assert_eq!(parse_ref("branches/main"), Some(RefKind::Branch));
        assert_eq!(parse_ref("branches/feat/x-1.2_3"), Some(RefKind::Branch));
        assert_eq!(parse_ref("proposals/pr-1"), Some(RefKind::Proposal));
        assert_eq!(parse_ref("conflicts/c.1"), Some(RefKind::Conflict));
    }

    #[test]
    fn grammar_violations_are_refused() {
        for bad in [
            "heads/main",
            "branches/",
            "branches/a..b",
            "branches/a/",
            "branches/a b",
            "proposals/a/b",
            "proposals/",
            "conflicts/",
            "",
        ] {
            assert_eq!(parse_ref(bad), None, "{bad}");
        }
        assert_eq!(parse_ref(&format!("branches/{}", "a".repeat(201))), None);
        assert_eq!(parse_ref(&format!("proposals/{}", "a".repeat(129))), None);
        assert_eq!(
            parse_ref(&format!("branches/{}", "a".repeat(200))),
            Some(RefKind::Branch)
        );
    }
}
