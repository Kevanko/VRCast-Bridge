//! H.264 Annex B access units and the parameter sets needed at a random access point.

fn start_code(data: &[u8], from: usize) -> Option<usize> {
    let first = from + 2;
    let (blocks, tail) = data.get(first..)?.as_chunks::<8>();
    let marker = |index, byte| byte == 1 && data[index - 2] == 0 && data[index - 1] == 0;
    const LOW_BITS: u64 = 0x0101_0101_0101_0101;
    const HIGH_BITS: u64 = 0x8080_8080_8080_8080;

    for (number, block) in blocks.iter().enumerate() {
        // Check a word at a time for a byte equal to 1. Only candidate
        // words need the byte checks, including markers across word boundaries.
        let word = u64::from_ne_bytes(*block) ^ LOW_BITS;
        if word.wrapping_sub(LOW_BITS) & !word & HIGH_BITS != 0 {
            let offset = first + number * block.len();
            if let Some(index) = block.iter().enumerate().find_map(|(i, &byte)| {
                marker(offset + i, byte).then_some(offset + i)
            }) {
                return Some(index);
            }
        }
    }

    let offset = data.len() - tail.len();
    tail.iter().enumerate().find_map(|(i, &byte)| {
        marker(offset + i, byte).then_some(offset + i)
    })
}

pub(super) fn nal_units(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut start = start_code(data, 0).map(|one| one + 1);
    std::iter::from_fn(move || {
        while let Some(first) = start {
            let Some(one) = start_code(data, first) else {
                start = None;
                return (first < data.len()).then(|| &data[first..]);
            };
            let mut end = one - 2;
            while end > first && data[end - 1] == 0 {
                end -= 1;
            }
            start = Some(one + 1);
            if first < end {
                return Some(&data[first..end]);
            }
        }
        None
    })
}

struct Rbsp<'a> {
    source: std::slice::Iter<'a, u8>,
    zeros: u8,
    current: u8,
    left: u8,
}

impl<'a> Rbsp<'a> {
    fn new(ebsp: &'a [u8]) -> Self {
        Self {
            source: ebsp.iter(),
            zeros: 0,
            current: 0,
            left: 0,
        }
    }

    fn byte(&mut self) -> Option<u8> {
        let mut byte = *self.source.next()?;
        if self.zeros == 2 {
            match byte {
                0..=2 => return None,
                3 => {
                    byte = *self.source.next()?;
                    if byte > 3 {
                        return None;
                    }
                    self.zeros = 0;
                }
                _ => {}
            }
        }
        self.zeros = if byte == 0 { self.zeros + 1 } else { 0 };
        Some(byte)
    }

    fn bit(&mut self) -> Option<u32> {
        if self.left == 0 {
            self.current = self.byte()?;
            self.left = 8;
        }
        self.left -= 1;
        Some(u32::from((self.current >> self.left) & 1))
    }

    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros == u32::BITS {
                return None;
            }
        }
        let mut code = 1;
        for _ in 0..zeros {
            code = (code << 1) | self.bit()?;
        }
        Some(code - 1)
    }
}

pub(super) fn parameter_sets(data: &[u8]) -> Option<(&[u8], &[u8])> {
    let mut sequence = [None; 32];
    let mut pictures = [None::<(usize, &[u8])>; 256];
    let mut selected = None;

    for nal in nal_units(data) {
        let header = nal[0];
        let kind = header & 31;
        if header & 0x80 != 0 || (matches!(kind, 5 | 7 | 8) && header & 0x60 == 0) {
            return None;
        }
        let mut bits = Rbsp::new(&nal[1..]);
        match kind {
            7 => {
                for _ in 0..3 {
                    bits.byte()?; // profile, constraints, level
                }
                let id = bits.ue()? as usize;
                let slot = sequence.get_mut(id)?;
                if slot.is_some_and(|previous| previous != nal) {
                    // A PPS was interpreted against the previous definition
                    // of this SPS. Require an updated PPS before it is used.
                    for entry in &mut pictures {
                        if entry.is_some_and(|(sps_id, _)| sps_id == id) {
                            *entry = None;
                        }
                    }
                }
                *slot = Some(nal);
            }
            8 => {
                let id = bits.ue()? as usize;
                let sps_id = bits.ue()? as usize;
                *pictures.get_mut(id)? = sequence.get(sps_id)?.map(|_| (sps_id, nal));
            }
            5 => {
                bits.ue()?; // first_mb_in_slice
                let slice_type = bits.ue()?;
                if slice_type > 9 {
                    return None;
                }
                let pps_id = bits.ue()? as usize;
                let (sps_id, pps) = (*pictures.get(pps_id)?)?;
                let pair = (sequence[sps_id]?, pps);
                // Every slice of this IDR picture must resolve to the same
                // parameter sets, including slices after repeated headers.
                if selected.is_some_and(|previous| previous != pair) {
                    return None;
                }
                selected = Some(pair);
            }
            1..=4 | 19..=21 => return None,
            _ => {}
        }
    }
    selected
}
