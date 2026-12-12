use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Asset,
    Liability,
    Equity,
    Income,
    Expense,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Debit,
    Credit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub code: String,
    pub name: String,
    pub kind: Kind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountError {
    BadCode(String),
    DuplicateCode(String),
}

pub fn kind_of(code: &str) -> Result<Kind, AccountError> {
    if code.len() != 4 || !code.chars().all(|c| c.is_ascii_digit()) {
        return Err(AccountError::BadCode(code.to_string()));
    }
    match code.as_bytes()[0] {
        b'1' => Ok(Kind::Asset),
        b'2' => Ok(Kind::Liability),
        b'3' => Ok(Kind::Equity),
        b'4' => Ok(Kind::Income),
        b'5' => Ok(Kind::Expense),
        _ => Err(AccountError::BadCode(code.to_string())),
    }
}

pub fn normal_side(kind: Kind) -> Side {
    match kind {
        Kind::Asset | Kind::Expense => Side::Debit,
        Kind::Liability | Kind::Equity | Kind::Income => Side::Credit,
    }
}

#[derive(Debug, Default, Clone)]
pub struct Chart {
    pub accounts: BTreeMap<String, Account>,
}

pub fn add_account(chart: &mut Chart, code: &str, name: &str) -> Result<Account, AccountError> {
    let kind = kind_of(code)?;
    if chart.accounts.contains_key(code) {
        return Err(AccountError::DuplicateCode(code.to_string()));
    }
    let account = Account { code: code.to_string(), name: name.to_string(), kind };
    chart.accounts.insert(code.to_string(), account.clone());
    Ok(account)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_fix_the_kind() {
        assert_eq!(kind_of("1000"), Ok(Kind::Asset));
        assert_eq!(kind_of("4100"), Ok(Kind::Income));
        assert_eq!(kind_of("6000"), Err(AccountError::BadCode("6000".into())));
        assert_eq!(kind_of("100"), Err(AccountError::BadCode("100".into())));
    }

    #[test]
    fn normal_sides() {
        assert_eq!(normal_side(Kind::Expense), Side::Debit);
        assert_eq!(normal_side(Kind::Income), Side::Credit);
    }

    #[test]
    fn duplicate_codes_are_refused() {
        let mut chart = Chart::default();
        add_account(&mut chart, "1000", "Cash").unwrap();
        assert_eq!(add_account(&mut chart, "1000", "Cash again"), Err(AccountError::DuplicateCode("1000".into())));
    }
}
