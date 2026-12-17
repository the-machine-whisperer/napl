const POLYNOMIAL: u32 = 0xEDB8_8320;

const TABLE: [u32; 256] = build_table();

const fn build_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut index = 0;
    while index < 256 {
        let mut value = index as u32;
        let mut bit = 0;
        while bit < 8 {
            value = if value & 1 == 1 {
                (value >> 1) ^ POLYNOMIAL
            } else {
                value >> 1
            };
            bit += 1;
        }
        table[index] = value;
        index += 1;
    }
    table
}

pub fn crc32(bytes: &[u8]) -> u32 {
    let mut state = 0xFFFF_FFFFu32;
    for byte in bytes {
        let slot = usize::from(u8::try_from((state ^ u32::from(*byte)) & 0xFF).unwrap_or(0));
        state = (state >> 8) ^ TABLE[slot];
    }
    !state
}

#[cfg(test)]
mod tests {
    use super::crc32;

    #[test]
    fn the_standard_check_value_matches() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn the_empty_input_is_zero() {
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn one_flipped_bit_changes_the_checksum() {
        assert_ne!(
            crc32(b"{\"kind\":\"event\"}"),
            crc32(b"{\"kind\":\"evenu\"}")
        );
    }
}
