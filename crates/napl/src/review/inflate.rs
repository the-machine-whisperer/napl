use std::io::{self, Read};

const MAX_OUTPUT: usize = 128 * 1024 * 1024;
const MAX_BITS: usize = 15;
const LENGTH_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LENGTH_EXTRA: [u32; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DISTANCE_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DISTANCE_EXTRA: [u32; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];
const ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

fn corrupt(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("corrupt zlib stream: {what}"),
    )
}

struct Bits<'a, R: Read> {
    source: &'a mut R,
    held: u32,
    count: u32,
}

impl<R: Read> Bits<'_, R> {
    fn byte(&mut self) -> io::Result<u8> {
        let mut one = [0u8; 1];
        self.source.read_exact(&mut one)?;
        Ok(one[0])
    }

    fn take(&mut self, wanted: u32) -> io::Result<u32> {
        while self.count < wanted {
            self.held |= u32::from(self.byte()?) << self.count;
            self.count += 8;
        }
        let value = self.held & ((1u32 << wanted) - 1);
        self.held >>= wanted;
        self.count -= wanted;
        Ok(value)
    }

    fn align(&mut self) {
        self.held = 0;
        self.count = 0;
    }
}

struct Code {
    counts: [u16; MAX_BITS + 1],
    symbols: Vec<u16>,
}

fn code(lengths: &[u8]) -> Code {
    let mut counts = [0u16; MAX_BITS + 1];
    for length in lengths {
        counts[usize::from(*length)] += 1;
    }
    counts[0] = 0;
    let mut offsets = [0u16; MAX_BITS + 2];
    for length in 1..=MAX_BITS {
        offsets[length + 1] = offsets[length] + counts[length];
    }
    let mut symbols = vec![0u16; usize::from(offsets[MAX_BITS + 1])];
    for (symbol, length) in lengths.iter().enumerate() {
        if *length != 0 {
            let slot = &mut offsets[usize::from(*length)];
            symbols[usize::from(*slot)] = symbol as u16;
            *slot += 1;
        }
    }
    Code { counts, symbols }
}

fn decode<R: Read>(bits: &mut Bits<'_, R>, code: &Code) -> io::Result<u16> {
    let (mut value, mut first, mut index) = (0i32, 0i32, 0i32);
    for length in 1..=MAX_BITS {
        value |= bits.take(1)? as i32;
        let count = i32::from(code.counts[length]);
        if value - first < count {
            return code
                .symbols
                .get((index + value - first) as usize)
                .copied()
                .ok_or_else(|| corrupt("a code with no symbol"));
        }
        index += count;
        first = (first + count) << 1;
        value <<= 1;
    }
    Err(corrupt("a code that is too long"))
}

fn fixed() -> (Code, Code) {
    let lengths: Vec<u8> = (0..288)
        .map(|symbol| match symbol {
            0..=143 => 8,
            144..=255 => 9,
            256..=279 => 7,
            _ => 8,
        })
        .collect();
    (code(&lengths), code(&[5u8; 30]))
}

fn dynamic<R: Read>(bits: &mut Bits<'_, R>) -> io::Result<(Code, Code)> {
    let literals = bits.take(5)? as usize + 257;
    let distances = bits.take(5)? as usize + 1;
    let meta = bits.take(4)? as usize + 4;
    let mut lengths = [0u8; 19];
    for position in ORDER.iter().take(meta) {
        lengths[*position] = bits.take(3)? as u8;
    }
    let outer = code(&lengths);
    let total = literals + distances;
    let mut found: Vec<u8> = Vec::with_capacity(total);
    while found.len() < total {
        let (value, times) = match decode(bits, &outer)? {
            symbol @ 0..=15 => (symbol as u8, 1),
            16 => (
                *found.last().ok_or_else(|| corrupt("a repeat of nothing"))?,
                bits.take(2)? as usize + 3,
            ),
            17 => (0, bits.take(3)? as usize + 3),
            18 => (0, bits.take(7)? as usize + 11),
            _ => return Err(corrupt("an unknown length symbol")),
        };
        found.extend(std::iter::repeat_n(value, times));
    }
    if found.len() != total {
        return Err(corrupt("too many code lengths"));
    }
    let (literal, distance) = found.split_at(literals);
    Ok((code(literal), code(distance)))
}

fn block<R: Read>(
    bits: &mut Bits<'_, R>,
    codes: &(Code, Code),
    out: &mut Vec<u8>,
) -> io::Result<()> {
    loop {
        let symbol = decode(bits, &codes.0)?;
        match symbol {
            0..=255 => out.push(symbol as u8),
            256 => return Ok(()),
            _ => {
                let slot = usize::from(symbol - 257);
                let length =
                    usize::from(*LENGTH_BASE.get(slot).ok_or_else(|| corrupt("a length"))?)
                        + bits.take(LENGTH_EXTRA[slot])? as usize;
                let slot = usize::from(decode(bits, &codes.1)?);
                let back = usize::from(
                    *DISTANCE_BASE
                        .get(slot)
                        .ok_or_else(|| corrupt("a distance"))?,
                ) + bits.take(DISTANCE_EXTRA[slot])? as usize;
                let start = out
                    .len()
                    .checked_sub(back)
                    .ok_or_else(|| corrupt("a distance before the start"))?;
                for from in start..start + length {
                    out.push(out[from]);
                }
            }
        }
        if out.len() > MAX_OUTPUT {
            return Err(corrupt("an object larger than the gate reads"));
        }
    }
}

fn stored<R: Read>(bits: &mut Bits<'_, R>, out: &mut Vec<u8>) -> io::Result<()> {
    bits.align();
    let length = u16::from_le_bytes([bits.byte()?, bits.byte()?]);
    let check = u16::from_le_bytes([bits.byte()?, bits.byte()?]);
    if length != !check {
        return Err(corrupt("a stored block length"));
    }
    for _ in 0..length {
        out.push(bits.byte()?);
    }
    if out.len() > MAX_OUTPUT {
        return Err(corrupt("an object larger than the gate reads"));
    }
    Ok(())
}

pub fn zlib<R: Read>(source: &mut R) -> io::Result<Vec<u8>> {
    let mut bits = Bits {
        source,
        held: 0,
        count: 0,
    };
    let (method, flags) = (bits.byte()?, bits.byte()?);
    if method & 0x0f != 8
        || flags & 0x20 != 0
        || (u16::from(method) << 8 | u16::from(flags)) % 31 != 0
    {
        return Err(corrupt("a header"));
    }
    let mut out = Vec::new();
    loop {
        let last = bits.take(1)? == 1;
        match bits.take(2)? {
            0 => stored(&mut bits, &mut out)?,
            1 => block(&mut bits, &fixed(), &mut out)?,
            2 => {
                let codes = dynamic(&mut bits)?;
                block(&mut bits, &codes, &mut out)?;
            }
            _ => return Err(corrupt("a block type")),
        }
        if last {
            return Ok(out);
        }
    }
}
