const GOLDEN: u64 = 0x9E37_79B9_7F4A_7C15;

const FNV_OFFSET: u64 = 0xCBF2_9CE4_8422_2325;

const FNV_PRIME: u64 = 0x0000_0100_0000_01B3;

pub struct Rng {
    state: u64,
}

pub fn fnv1a(text: &str) -> u64 {
    text.bytes().fold(FNV_OFFSET, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(FNV_PRIME)
    })
}

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng { state: seed }
    }

    pub fn for_stream(seed: u64, stream: &str) -> Rng {
        let mut mixer = Rng::new(seed ^ fnv1a(stream).rotate_left(17));
        mixer.next_u64();
        Rng::new(mixer.next_u64())
    }

    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(GOLDEN);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub fn below(&mut self, bound: usize) -> usize {
        let wide = u64::try_from(bound).unwrap_or(u64::MAX).max(1);
        usize::try_from(self.next_u64() % wide).unwrap_or(0)
    }

    pub fn between(&mut self, low: usize, high: usize) -> usize {
        low + self.below(high - low + 1)
    }

    pub fn shuffle<T>(&mut self, items: &mut [T]) {
        for index in (1..items.len()).rev() {
            let other = self.below(index + 1);
            items.swap(index, other);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draw(rng: &mut Rng) -> Vec<u64> {
        (0..8).map(|_| rng.next_u64()).collect()
    }

    #[test]
    fn the_same_seed_gives_the_same_stream() {
        assert_eq!(draw(&mut Rng::new(7)), draw(&mut Rng::new(7)));
    }

    #[test]
    fn different_seeds_give_different_streams() {
        assert_ne!(draw(&mut Rng::new(7)), draw(&mut Rng::new(8)));
    }

    #[test]
    fn named_streams_are_independent_of_each_other_and_stable() {
        assert_eq!(
            draw(&mut Rng::for_stream(1, "a")),
            draw(&mut Rng::for_stream(1, "a"))
        );
        assert_ne!(
            draw(&mut Rng::for_stream(1, "a")),
            draw(&mut Rng::for_stream(1, "b"))
        );
        assert_ne!(
            draw(&mut Rng::for_stream(1, "a")),
            draw(&mut Rng::for_stream(2, "a"))
        );
    }

    #[test]
    fn the_first_outputs_for_a_fixed_seed_are_pinned() {
        let mut rng = Rng::new(0);
        assert_eq!(rng.next_u64(), 0xE220_A839_7B1D_CDAF);
        assert_eq!(rng.next_u64(), 0x6E78_9E6A_A1B9_65F4);
    }

    #[test]
    fn bounded_draws_stay_inside_their_bounds() {
        let mut rng = Rng::new(3);
        assert!((0..500).all(|_| rng.below(7) < 7));
        assert!((0..500).all(|_| (4..=9).contains(&rng.between(4, 9))));
    }

    #[test]
    fn a_shuffle_keeps_every_element() {
        let mut items: Vec<usize> = (0..50).collect();
        Rng::new(11).shuffle(&mut items);
        let mut sorted = items.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, (0..50).collect::<Vec<usize>>());
        assert_ne!(items, sorted);
    }

    #[test]
    fn fnv1a_matches_the_published_vectors() {
        assert_eq!(fnv1a(""), 0xCBF2_9CE4_8422_2325);
        assert_eq!(fnv1a("a"), 0xAF63_DC4C_8601_EC8C);
    }
}
