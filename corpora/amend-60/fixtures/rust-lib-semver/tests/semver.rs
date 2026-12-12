use semver_lite::{ParseError, Part, Req, Version};

fn v(text: &str) -> Version {
    Version::parse(text).unwrap()
}

#[test]
fn parses_and_orders_versions() {
    assert!(v("1.2.3") < v("1.10.0"));
    assert!(v("1.0.0-rc.1") < v("1.0.0"));
    assert!(v("2.0.0") > v("1.99.99"));
    assert_eq!(Version::parse("1.2"), Err(ParseError::WrongPartCount(2)));
    assert_eq!(Version::parse("1.x.3"), Err(ParseError::NotANumber("x".into())));
    assert_eq!(Version::parse(""), Err(ParseError::Empty));
}

#[test]
fn bumps_reset_lower_parts() {
    assert_eq!(v("1.4.2-beta").bump(Part::Minor), v("1.5.0"));
    assert_eq!(v("1.4.2").bump(Part::Major), v("2.0.0"));
    assert_eq!(v("1.4.2").bump(Part::Patch), v("1.4.3"));
}

#[test]
fn caret_and_tilde_ranges() {
    let caret = Req::parse("^1.2").unwrap();
    assert!(caret.matches(&v("1.9.0")));
    assert!(!caret.matches(&v("2.0.0")));
    assert!(!caret.matches(&v("1.1.9")));
    let zero = Req::parse("^0.3").unwrap();
    assert!(zero.matches(&v("0.3.7")));
    assert!(!zero.matches(&v("0.4.0")));
    let tilde = Req::parse("~1.2.3").unwrap();
    assert!(tilde.matches(&v("1.2.9")));
    assert!(!tilde.matches(&v("1.3.0")));
}

#[test]
fn comparison_requirements_skip_prereleases() {
    assert!(Req::parse(">=1.0").unwrap().matches(&v("3.0.0")));
    assert!(Req::parse("<2").unwrap().matches(&v("1.9.9")));
    assert!(Req::parse("=1.2.3").unwrap().matches(&v("1.2.3")));
    assert!(!Req::parse(">=1.0").unwrap().matches(&v("1.5.0-alpha")));
}
