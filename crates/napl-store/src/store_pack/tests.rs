use super::*;

fn weights(counts: &[u64]) -> Vec<PackWeight> {
    counts
        .iter()
        .enumerate()
        .map(|(index, objects)| PackWeight {
            pack: format!("p{index:04}"),
            objects: *objects,
        })
        .collect()
}

fn rolled_counts(counts: &[u64], base: u64) -> Vec<u64> {
    let packs = weights(counts);
    let mut rolled: Vec<u64> = plan_geometric(&packs, base)
        .iter()
        .map(|name| {
            packs
                .iter()
                .find(|weight| &weight.pack == name)
                .map(|weight| weight.objects)
                .unwrap_or(0)
        })
        .collect();
    rolled.sort_unstable();
    rolled
}

fn geometric(counts: &[u64], base: u64) -> bool {
    let mut sorted = counts.to_vec();
    sorted.sort_unstable();
    sorted.windows(2).all(|pair| pair[1] >= base * pair[0])
}

#[test]
fn no_override_is_the_shipped_base_and_schedule() {
    let shipped = schedule_from(None).unwrap();
    assert_eq!(shipped.base, SHIPPED_BASE);
    assert_eq!(shipped.gc_every, SHIPPED_GC_EVERY);
    assert_eq!(shipped.base_source, BaseSource::Shipped);
    assert_eq!(shipped.base_source.as_wire(), "shipped");
}

#[test]
fn an_override_of_at_least_two_is_taken_and_anything_else_is_refused() {
    let eight = schedule_from(Some("8")).unwrap();
    assert_eq!(
        (eight.base, eight.base_source),
        (8, BaseSource::Environment)
    );
    assert_eq!(eight.base_source.as_wire(), "env");
    for bad in ["1", "0", "", "two", "-3", "2.5"] {
        assert!(schedule_from(Some(bad)).is_err(), "accepted {bad:?}");
    }
}

#[test]
fn fewer_than_two_packs_or_an_existing_progression_merge_nothing() {
    assert!(rolled_counts(&[], 2).is_empty());
    assert!(rolled_counts(&[7], 2).is_empty());
    assert!(rolled_counts(&[1, 2, 4, 8], 2).is_empty());
    assert!(rolled_counts(&[1, 8, 64], 8).is_empty());
}

#[test]
fn equal_packs_merge_and_the_roll_stops_below_a_large_enough_pack() {
    assert_eq!(rolled_counts(&[5, 5], 2), vec![5, 5]);
    assert_eq!(rolled_counts(&[1, 1, 1, 100], 2), vec![1, 1, 1]);
    assert_eq!(rolled_counts(&[1, 4, 64], 8), vec![1, 4]);
    assert_eq!(rolled_counts(&[3, 3, 3, 10], 2), vec![3, 3, 3, 10]);
}

#[test]
fn a_merge_always_leaves_a_geometric_progression_with_logarithmic_count() {
    for base in [2u64, 3, 4, 8] {
        let mut packs: Vec<u64> = Vec::new();
        for commit in 1..=2000u64 {
            packs.push(7);
            if commit % SHIPPED_GC_EVERY != 0 {
                continue;
            }
            let rolled = rolled_counts(&packs, base);
            let merged: u64 = rolled.iter().sum();
            for count in &rolled {
                let at = packs.iter().position(|held| held == count).unwrap();
                packs.remove(at);
            }
            if merged > 0 {
                packs.push(merged);
            }
            assert!(
                geometric(&packs, base),
                "base {base} at {commit}: {packs:?}"
            );
            let total: u64 = packs.iter().sum();
            let bound = (total as f64).log(base as f64).floor() as usize + 1;
            assert!(
                packs.len() <= bound,
                "base {base} at {commit}: {} packs",
                packs.len()
            );
        }
    }
}
