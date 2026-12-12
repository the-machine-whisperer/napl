use std::cmp::Ordering;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    Empty,
    WrongPartCount(usize),
    NotANumber(String),
    LeadingZero(String),
    EmptyPreRelease,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ParseError::Empty => write!(f, "empty version"),
            ParseError::WrongPartCount(n) => write!(f, "expected 3 parts, found {n}"),
            ParseError::NotANumber(part) => write!(f, "{part:?} is not a number"),
            ParseError::LeadingZero(part) => write!(f, "{part:?} has a leading zero"),
            ParseError::EmptyPreRelease => write!(f, "empty pre-release"),
        }
    }
}

impl std::error::Error for ParseError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    Major,
    Minor,
    Patch,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Option<String>,
}

pub(crate) fn parse_number(part: &str) -> Result<u64, ParseError> {
    if part.len() > 1 && part.starts_with('0') {
        return Err(ParseError::LeadingZero(part.to_string()));
    }
    part.parse::<u64>().map_err(|_| ParseError::NotANumber(part.to_string()))
}

impl Version {
    pub fn new(major: u64, minor: u64, patch: u64) -> Version {
        Version { major, minor, patch, pre: None }
    }

    pub fn parse(text: &str) -> Result<Version, ParseError> {
        let text = text.trim();
        if text.is_empty() {
            return Err(ParseError::Empty);
        }
        let (core, pre) = match text.split_once('-') {
            Some((_, "")) => return Err(ParseError::EmptyPreRelease),
            Some((core, pre)) => (core, Some(pre.to_string())),
            None => (text, None),
        };
        let parts: Vec<&str> = core.split('.').collect();
        if parts.len() != 3 {
            return Err(ParseError::WrongPartCount(parts.len()));
        }
        Ok(Version {
            major: parse_number(parts[0])?,
            minor: parse_number(parts[1])?,
            patch: parse_number(parts[2])?,
            pre,
        })
    }

    pub fn bump(&self, part: Part) -> Version {
        match part {
            Part::Major => Version::new(self.major + 1, 0, 0),
            Part::Minor => Version::new(self.major, self.minor + 1, 0),
            Part::Patch => Version::new(self.major, self.minor, self.patch + 1),
        }
    }

    pub fn is_prerelease(&self) -> bool {
        self.pre.is_some()
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if let Some(pre) = &self.pre {
            write!(f, "-{pre}")?;
        }
        Ok(())
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Version) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (&self.pre, &other.pre) {
                (None, None) => Ordering::Equal,
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (Some(a), Some(b)) => a.cmp(b),
            })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Version) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_leading_zero() {
        assert_eq!(Version::parse("01.2.3"), Err(ParseError::LeadingZero("01".into())));
    }

    #[test]
    fn display_round_trips() {
        assert_eq!(Version::parse("1.0.0-rc.1").unwrap().to_string(), "1.0.0-rc.1");
    }
}
