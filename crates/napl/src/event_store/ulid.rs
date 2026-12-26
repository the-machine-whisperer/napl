use std::fs::File;
use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};

use sha2::{Digest, Sha256};

use super::clock::{now_millis, now_nanos};

const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const RANDOM_BITS: u32 = 80;
const RANDOM_MASK: u128 = (1u128 << RANDOM_BITS) - 1;
const TIME_MASK: u64 = (1u64 << 48) - 1;

pub const LENGTH: usize = 26;
const TIME_CHARS: usize = 10;

pub fn encode(millis: u64, random: u128) -> String {
    let value = (u128::from(millis & TIME_MASK) << RANDOM_BITS) | (random & RANDOM_MASK);
    (0..LENGTH)
        .map(|position| {
            let shift = 5 * u32::try_from(LENGTH - 1 - position).unwrap_or(0);
            let slot = usize::try_from((value >> shift) & 31).unwrap_or(0);
            char::from(ALPHABET[slot])
        })
        .collect()
}

pub fn is_valid(text: &str) -> bool {
    text.len() == LENGTH
        && text.as_bytes()[0] <= b'7'
        && text.bytes().all(|byte| ALPHABET.contains(&byte))
}

pub fn millis_of(text: &str) -> Option<u64> {
    is_valid(text).then(|| {
        text.bytes().take(TIME_CHARS).fold(0u64, |acc, byte| {
            let digit = ALPHABET.iter().position(|slot| *slot == byte).unwrap_or(0);
            (acc << 5) | u64::try_from(digit).unwrap_or(0)
        })
    })
}

pub fn random_bytes(count: usize) -> Vec<u8> {
    let mut bytes = vec![0u8; count];
    let read = File::open("/dev/urandom").and_then(|mut source| source.read_exact(&mut bytes));
    if read.is_err() {
        bytes = fallback_bytes(count);
    }
    bytes
}

pub fn fresh_random() -> u128 {
    random_bytes(10)
        .iter()
        .fold(0u128, |acc, byte| (acc << 8) | u128::from(*byte))
}

fn fallback_bytes(count: usize) -> Vec<u8> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = now_nanos();
    let mut seed = Sha256::new();
    seed.update(std::process::id().to_le_bytes());
    seed.update(nanos.to_le_bytes());
    seed.update(COUNTER.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    let seed = seed.finalize();
    (0u32..)
        .flat_map(|block| {
            let mut hasher = Sha256::new();
            hasher.update(seed);
            hasher.update(block.to_le_bytes());
            hasher.finalize().to_vec()
        })
        .take(count)
        .collect()
}

#[derive(Debug, Default)]
pub struct Generator {
    last_millis: u64,
    last_random: u128,
    issued: bool,
}

impl Generator {
    pub fn new() -> Generator {
        Generator::default()
    }

    pub fn next_id(&mut self) -> String {
        let now = now_millis();
        let (millis, random) = if self.issued && now <= self.last_millis {
            let bumped = self.last_random + 1;
            if bumped > RANDOM_MASK {
                (self.last_millis + 1, fresh_random())
            } else {
                (self.last_millis, bumped)
            }
        } else {
            (now, fresh_random())
        };
        self.issued = true;
        self.last_millis = millis;
        self.last_random = random;
        encode(millis, random)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_zero_value_is_twenty_six_zeros() {
        assert_eq!(encode(0, 0), "0".repeat(26));
    }

    #[test]
    fn the_time_prefix_is_ten_characters_and_orders_by_time() {
        let early = encode(1_000, 5);
        let late = encode(1_001, 0);
        assert!(early < late);
        assert_eq!(&encode(0x0001_0000_0000, 0)[..10], "0004000000");
    }

    #[test]
    fn the_random_part_fills_the_last_sixteen_characters() {
        assert_eq!(&encode(0, 31)[10..], "000000000000000Z");
        assert_eq!(&encode(0, u128::MAX)[10..], "ZZZZZZZZZZZZZZZZ");
        assert_eq!(&encode(u64::MAX, 0)[..10], "7ZZZZZZZZZ");
    }

    #[test]
    fn the_time_of_an_id_reads_back() {
        assert_eq!(
            millis_of(&encode(1_766_000_000_123, 7)),
            Some(1_766_000_000_123)
        );
        assert_eq!(millis_of("not-an-id"), None);
    }

    #[test]
    fn a_generator_is_strictly_increasing_inside_one_millisecond() {
        let mut generator = Generator::new();
        let ids: Vec<String> = (0..2000).map(|_| generator.next_id()).collect();
        assert!(ids.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(ids.iter().all(|id| is_valid(id)));
    }

    #[test]
    fn validity_rejects_the_wrong_length_the_overflow_head_and_foreign_letters() {
        assert!(is_valid("01J2KBENCH0000000000000000"));
        assert!(!is_valid("01J2KBENCH000000000000000"));
        assert!(!is_valid("81J2KBENCH0000000000000000"));
        assert!(!is_valid("01J2KBENCH000000000000000U"));
        assert!(!is_valid("01j2kbench0000000000000000"));
    }

    #[test]
    fn the_fallback_expands_to_any_length_and_differs_between_calls() {
        assert_eq!(fallback_bytes(70).len(), 70);
        assert_ne!(fallback_bytes(16), fallback_bytes(16));
    }

    #[test]
    fn two_generators_do_not_collide() {
        let mut first = Generator::new();
        let mut second = Generator::new();
        assert_ne!(first.next_id(), second.next_id());
    }
}
