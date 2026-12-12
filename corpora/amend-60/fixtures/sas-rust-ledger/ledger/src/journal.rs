use crate::accounts::{normal_side, Chart, Side};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Posting {
    pub account: String,
    pub side: Side,
    pub cents: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub date: String,
    pub memo: String,
    pub postings: Vec<Posting>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JournalError {
    TooFewPostings,
    NonPositiveAmount,
    UnknownAccount(String),
    Unbalanced { debits: i64, credits: i64 },
}

#[derive(Debug, Default, Clone)]
pub struct Journal {
    pub entries: Vec<Entry>,
}

fn side_total(entry: &Entry, side: Side) -> i64 {
    entry.postings.iter().filter(|p| p.side == side).map(|p| p.cents).sum()
}

pub fn validate(chart: &Chart, entry: &Entry) -> Result<(), JournalError> {
    if entry.postings.len() < 2 {
        return Err(JournalError::TooFewPostings);
    }
    for posting in &entry.postings {
        if posting.cents <= 0 {
            return Err(JournalError::NonPositiveAmount);
        }
        if !chart.accounts.contains_key(&posting.account) {
            return Err(JournalError::UnknownAccount(posting.account.clone()));
        }
    }
    let debits = side_total(entry, Side::Debit);
    let credits = side_total(entry, Side::Credit);
    if debits != credits {
        return Err(JournalError::Unbalanced { debits, credits });
    }
    Ok(())
}

pub fn post(journal: &mut Journal, chart: &Chart, entry: Entry) -> Result<(), JournalError> {
    validate(chart, &entry)?;
    journal.entries.push(entry);
    Ok(())
}

pub fn trial_balance(journal: &Journal, chart: &Chart) -> Vec<(String, i64)> {
    chart
        .accounts
        .values()
        .map(|account| {
            let normal = normal_side(account.kind);
            let balance = journal
                .entries
                .iter()
                .flat_map(|entry| entry.postings.iter())
                .filter(|posting| posting.account == account.code)
                .map(|posting| if posting.side == normal { posting.cents } else { -posting.cents })
                .sum();
            (account.code.clone(), balance)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::add_account;

    fn chart() -> Chart {
        let mut chart = Chart::default();
        add_account(&mut chart, "1000", "Cash").unwrap();
        add_account(&mut chart, "4000", "Sales").unwrap();
        add_account(&mut chart, "5000", "Rent").unwrap();
        chart
    }

    fn posting(account: &str, side: Side, cents: i64) -> Posting {
        Posting { account: account.into(), side, cents }
    }

    fn entry(postings: Vec<Posting>) -> Entry {
        Entry { date: "2026-02-01".into(), memo: "test".into(), postings }
    }

    #[test]
    fn balanced_entries_post_and_unbalanced_are_refused() {
        let chart = chart();
        let mut journal = Journal::default();
        let sale = entry(vec![posting("1000", Side::Debit, 5000), posting("4000", Side::Credit, 5000)]);
        assert_eq!(post(&mut journal, &chart, sale), Ok(()));
        let bad = entry(vec![posting("1000", Side::Debit, 5000), posting("4000", Side::Credit, 4000)]);
        assert_eq!(post(&mut journal, &chart, bad), Err(JournalError::Unbalanced { debits: 5000, credits: 4000 }));
        assert_eq!(journal.entries.len(), 1);
    }

    #[test]
    fn entry_rules() {
        let chart = chart();
        assert_eq!(validate(&chart, &entry(vec![posting("1000", Side::Debit, 1)])), Err(JournalError::TooFewPostings));
        let zero = entry(vec![posting("1000", Side::Debit, 0), posting("4000", Side::Credit, 0)]);
        assert_eq!(validate(&chart, &zero), Err(JournalError::NonPositiveAmount));
        let unknown = entry(vec![posting("1000", Side::Debit, 1), posting("4999", Side::Credit, 1)]);
        assert_eq!(validate(&chart, &unknown), Err(JournalError::UnknownAccount("4999".into())));
    }

    #[test]
    fn trial_balance_signs_by_normal_side() {
        let chart = chart();
        let mut journal = Journal::default();
        post(&mut journal, &chart, entry(vec![posting("1000", Side::Debit, 5000), posting("4000", Side::Credit, 5000)])).unwrap();
        post(&mut journal, &chart, entry(vec![posting("5000", Side::Debit, 1200), posting("1000", Side::Credit, 1200)])).unwrap();
        assert_eq!(
            trial_balance(&journal, &chart),
            vec![("1000".to_string(), 3800), ("4000".to_string(), 5000), ("5000".to_string(), 1200)]
        );
    }
}
