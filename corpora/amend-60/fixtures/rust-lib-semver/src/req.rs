use crate::version::{parse_number, ParseError, Version};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Exact,
    AtLeast,
    Below,
    Caret,
    Tilde,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Req {
    pub op: Op,
    pub major: u64,
    pub minor: Option<u64>,
    pub patch: Option<u64>,
}

impl Req {
    pub fn parse(text: &str) -> Result<Req, ParseError> {
        let text = text.trim();
        let (op, rest) = if let Some(rest) = text.strip_prefix(">=") {
            (Op::AtLeast, rest)
        } else if let Some(rest) = text.strip_prefix('<') {
            (Op::Below, rest)
        } else if let Some(rest) = text.strip_prefix('^') {
            (Op::Caret, rest)
        } else if let Some(rest) = text.strip_prefix('~') {
            (Op::Tilde, rest)
        } else if let Some(rest) = text.strip_prefix('=') {
            (Op::Exact, rest)
        } else {
            (Op::Caret, text)
        };
        let rest = rest.trim();
        if rest.is_empty() {
            return Err(ParseError::Empty);
        }
        let parts: Vec<&str> = rest.split('.').collect();
        if parts.len() > 3 {
            return Err(ParseError::WrongPartCount(parts.len()));
        }
        Ok(Req {
            op,
            major: parse_number(parts[0])?,
            minor: parts.get(1).map(|p| parse_number(p)).transpose()?,
            patch: parts.get(2).map(|p| parse_number(p)).transpose()?,
        })
    }

    fn floor(&self) -> Version {
        Version::new(self.major, self.minor.unwrap_or(0), self.patch.unwrap_or(0))
    }

    fn ceiling(&self) -> Version {
        match (self.op, self.minor, self.patch) {
            (Op::Tilde, Some(minor), _) => Version::new(self.major, minor + 1, 0),
            (Op::Caret, Some(minor), _) if self.major == 0 => Version::new(0, minor + 1, 0),
            _ => Version::new(self.major + 1, 0, 0),
        }
    }

    pub fn matches(&self, version: &Version) -> bool {
        if version.is_prerelease() {
            return false;
        }
        match self.op {
            Op::Exact => *version == self.floor(),
            Op::AtLeast => *version >= self.floor(),
            Op::Below => *version < self.floor(),
            Op::Caret | Op::Tilde => *version >= self.floor() && *version < self.ceiling(),
        }
    }
}
