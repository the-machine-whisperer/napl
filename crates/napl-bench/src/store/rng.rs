const GOLDEN: u64 = 0x9E37_79B9_7F4A_7C15;

pub struct Rng(u64);

impl Rng {
    pub fn stream(seed: u64, stream: u64) -> Rng {
        let mut mixer = Rng(seed ^ stream.wrapping_mul(GOLDEN));
        let first = mixer.draw();
        Rng(first)
    }

    pub fn draw(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(GOLDEN);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        mixed ^ (mixed >> 31)
    }

    pub fn below(&mut self, bound: usize) -> usize {
        let wide = u64::try_from(bound.max(1)).unwrap_or(1);
        usize::try_from(self.draw() % wide).unwrap_or(0)
    }

    pub fn between(&mut self, low: usize, high: usize) -> usize {
        low + self.below(high - low + 1)
    }

    pub fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len())]
    }
}

#[cfg(test)]
impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_seed_draws_the_same_sequence() {
        let mut left = Rng::new(42);
        let mut right = Rng::new(42);
        let drawn: Vec<u64> = (0..16).map(|_| left.draw()).collect();
        let again: Vec<u64> = (0..16).map(|_| right.draw()).collect();
        assert_eq!(drawn, again);
    }

    #[test]
    fn a_different_seed_or_stream_draws_a_different_sequence() {
        assert_ne!(Rng::new(1).draw(), Rng::new(2).draw());
        assert_ne!(Rng::stream(7, 1).draw(), Rng::stream(7, 2).draw());
        assert_eq!(Rng::stream(7, 1).draw(), Rng::stream(7, 1).draw());
    }

    #[test]
    fn between_stays_inside_its_inclusive_bounds_and_reaches_both() {
        let mut rng = Rng::new(9);
        let drawn: Vec<usize> = (0..400).map(|_| rng.between(3, 8)).collect();
        assert!(drawn.iter().all(|value| (3..=8).contains(value)));
        assert!(drawn.contains(&3));
        assert!(drawn.contains(&8));
    }

    #[test]
    fn pick_returns_a_member_of_the_slice() {
        let mut rng = Rng::new(11);
        let items = ["a", "b", "c"];
        assert!((0..50).all(|_| items.contains(&rng.pick(&items))));
    }
}
