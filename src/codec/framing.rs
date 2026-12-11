//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Cutting bytes into records on a delimiter. For CSV a delimiter inside a quoted field is
//! data, so a record can span several delimiters.

use super::CsvDialect;
use super::csv::CsvQuoteState;
use crate::models::FileFormat;

/// Quote state after `first`, a record's first delimited piece; `None` unless the format
/// quotes. A streaming reader reads on while the state is in quotes.
pub(crate) fn record_quotes(
    format: &FileFormat,
    csv: &CsvDialect,
    first: &[u8],
) -> Option<CsvQuoteState> {
    matches!(format, FileFormat::Csv).then(|| {
        let mut quotes = CsvQuoteState::new(csv.resolve(first));
        quotes.feed(first);
        quotes
    })
}

/// Splits a buffer into record spans on `delimiter`, dropping a trailing empty
/// remainder and a stray `\r` before a `\n` delimiter (mirrors the file reader). With
/// `csv`, a delimiter inside a quoted field is data, as it is for the file reader.
pub(crate) fn split_records(
    data: &[u8],
    delimiter: &[u8],
    csv: Option<&CsvDialect>,
) -> Vec<super::format::RecordSpan> {
    let mut records = Vec::new();
    if delimiter.is_empty() {
        return records;
    }
    let newline = delimiter == b"\n";
    let finder = memchr::memmem::Finder::new(delimiter);
    // An `auto` separator is settled on the buffer's first line.
    let syntax = csv.map(|csv| {
        let first_line = finder.find(data).unwrap_or(data.len());
        csv.resolve(&data[..first_line])
    });
    let mut quotes = CsvQuoteState::new(syntax.unwrap_or_default());
    let (mut scanned, mut start, mut from) = (0, 0, 0);
    while let Some(at) = finder.find(&data[from..]).map(|at| from + at) {
        if let Some(syntax) = syntax {
            quotes.feed(&data[scanned..at]);
            scanned = at;
            if quotes.in_quotes() {
                from = at + 1;
                continue;
            }
            quotes = CsvQuoteState::new(syntax);
            scanned = at + delimiter.len();
        }
        let end = at - usize::from(newline && at > start && data[at - 1] == b'\r');
        records.push((start, end, start as u64));
        start = at + delimiter.len();
        from = start;
    }
    if start < data.len() {
        records.push((start, data.len(), start as u64));
    }
    records
}

/// Finds the complete `\n`-terminated records at the start of `data`, at most `max`, and calls
/// `on_line` with the offset of each record's `\n`. Returns the bytes those records span.
///
/// `data` must start at a record. With `csv`, a `\n` inside quotes is data. It scans 64 bytes at
/// a time, as simdcsv does: a quote bitmask and its prefix XOR mark what is inside quotes. Our
/// parser only opens a quote at the start of a field, so it stops before any other quote and the
/// caller reads on one record at a time. The two can therefore never disagree.
pub(crate) fn complete_lines(
    data: &[u8],
    csv: Option<super::CsvSyntax>,
    max: usize,
    mut on_line: impl FnMut(usize),
) -> usize {
    let quote = csv.and_then(|syntax| syntax.quote);
    let separator = csv.map_or(b'\n', |syntax| syntax.separator);
    let (mut found, mut consumed) = (0, 0);
    // All ones while a quote is open at the end of the previous block.
    let mut inside = 0u64;
    // Bit 0 is set when the next block's first byte may open a quote.
    let mut field_start = 1u64;
    for (index, chunk) in data.chunks(64).enumerate() {
        let mut block = [0u8; 64];
        block[..chunk.len()].copy_from_slice(chunk);
        let valid = u64::MAX >> (64 - chunk.len());
        let [newlines, quotes, separators] =
            masks(&block, [b'\n', quote.unwrap_or(b'\n'), separator]);
        let (newlines, quotes, separators) = (newlines & valid, quotes & valid, separators & valid);
        let mut lines = newlines;
        let mut stray = 0;
        if quote.is_some() {
            let parity = prefix_xor(quotes) ^ inside;
            let opening = quotes & !(parity ^ quotes);
            let boundaries = separators | newlines | quotes;
            stray = opening & !((boundaries << 1) | field_start);
            if stray != 0 {
                lines &= (1u64 << stray.trailing_zeros()) - 1;
            }
            lines &= !parity;
            inside = 0u64.wrapping_sub(parity >> 63);
            field_start = boundaries >> 63;
        }
        while lines != 0 {
            let at = index * 64 + lines.trailing_zeros() as usize;
            on_line(at);
            (found, consumed) = (found + 1, at + 1);
            if found == max {
                return consumed;
            }
            lines &= lines - 1;
        }
        if stray != 0 {
            break;
        }
    }
    consumed
}

/// Bit `i` is set when an odd number of bits up to and including `i` are set.
#[inline(always)]
fn prefix_xor(mut bits: u64) -> u64 {
    for shift in [1, 2, 4, 8, 16, 32] {
        bits ^= bits << shift;
    }
    bits
}

/// One bitmask per needle: bit `i` is set when `block[i]` equals it.
///
/// Runs once per 64 bytes on the reader thread. Spelled out without `[_; N].map`, whose
/// `try_map` LTO sometimes leaves out of line, so the loop stays one block of code.
#[cfg(target_arch = "aarch64")]
#[inline(always)]
fn masks(block: &[u8; 64], needles: [u8; 3]) -> [u64; 3] {
    use std::arch::aarch64::*;
    const BITS: [u8; 16] = [1, 2, 4, 8, 16, 32, 64, 128, 1, 2, 4, 8, 16, 32, 64, 128];
    // SAFETY: every load reads 16 bytes at offset 0, 16, 32 or 48 of the 64-byte `block`, or
    // all 16 bytes of `BITS`, so none leaves its array. NEON is enabled on every aarch64
    // target, which is all the other intrinsics need; they touch no memory.
    unsafe {
        let ptr = block.as_ptr();
        let lanes = [
            vld1q_u8(ptr),
            vld1q_u8(ptr.add(16)),
            vld1q_u8(ptr.add(32)),
            vld1q_u8(ptr.add(48)),
        ];
        let bits = vld1q_u8(BITS.as_ptr());
        let mask = |needle: u8| {
            let needle = vdupq_n_u8(needle);
            let hit = |lane| vandq_u8(vceqq_u8(lane, needle), bits);
            let (a, b, c, d) = (hit(lanes[0]), hit(lanes[1]), hit(lanes[2]), hit(lanes[3]));
            // Pairwise sums fold each run of 8 lanes into one byte of the mask, in order.
            let sum = vpaddq_u8(vpaddq_u8(a, b), vpaddq_u8(c, d));
            vgetq_lane_u64::<0>(vreinterpretq_u64_u8(vpaddq_u8(sum, sum)))
        };
        [mask(needles[0]), mask(needles[1]), mask(needles[2])]
    }
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn masks(block: &[u8; 64], needles: [u8; 3]) -> [u64; 3] {
    use std::arch::x86_64::*;
    // SAFETY: every load reads 16 bytes at offset 0, 16, 32 or 48 of the 64-byte `block`, so
    // none leaves it, and `loadu` allows any alignment. SSE2 is enabled on every x86_64
    // target, which is all the other intrinsics need; they touch no memory.
    unsafe {
        let ptr = block.as_ptr();
        let lanes = [
            _mm_loadu_si128(ptr.cast()),
            _mm_loadu_si128(ptr.add(16).cast()),
            _mm_loadu_si128(ptr.add(32).cast()),
            _mm_loadu_si128(ptr.add(48).cast()),
        ];
        let mask = |needle: u8| {
            let needle = _mm_set1_epi8(needle as i8);
            (0..4).fold(0u64, |mask, i| {
                let bits = _mm_movemask_epi8(_mm_cmpeq_epi8(lanes[i], needle)) as u16;
                mask | (u64::from(bits) << (16 * i))
            })
        };
        [mask(needles[0]), mask(needles[1]), mask(needles[2])]
    }
}

#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
fn masks(block: &[u8; 64], needles: [u8; 3]) -> [u64; 3] {
    needles.map(|needle| {
        (block.iter().enumerate()).fold(0u64, |mask, (i, &byte)| {
            mask | (u64::from(byte == needle) << i)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::CsvSyntax;

    /// Record ends as the one-record-at-a-time reader finds them.
    fn reference(data: &[u8], csv: Option<CsvSyntax>) -> Vec<usize> {
        let (mut ends, mut start) = (Vec::new(), 0);
        let mut quotes = csv.map(CsvQuoteState::new);
        for (at, _) in data.iter().enumerate().filter(|&(_, &byte)| byte == b'\n') {
            if let Some(quotes) = &mut quotes {
                quotes.feed(&data[start..=at]);
                if quotes.in_quotes() {
                    start = at + 1;
                    continue;
                }
                *quotes = CsvQuoteState::new(csv.unwrap());
            }
            ends.push(at);
            start = at + 1;
        }
        ends
    }

    fn scan(data: &[u8], csv: Option<CsvSyntax>, max: usize) -> (Vec<usize>, usize) {
        let mut ends = Vec::new();
        let consumed = complete_lines(data, csv, max, |end| ends.push(end));
        (ends, consumed)
    }

    #[test]
    fn complete_lines_never_disagrees_with_the_quote_state() {
        let csv = Some(CsvSyntax {
            separator: b',',
            quote: Some(b'"'),
        });
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let (mut stopped_early, mut total) = (0, 0);
        for _ in 0..20_000 {
            let len = (next() % 300) as usize;
            // Mostly well-formed quoting, with stray quotes and `\r` now and then.
            let data: Vec<u8> = (0..len)
                .map(|_| match next() % 20 {
                    0..=7 => b'a',
                    8..=10 => b',',
                    11..=14 => b'"',
                    15..=17 => b'\n',
                    18 => b'\r',
                    _ => b';',
                })
                .collect();
            for csv in [csv, None] {
                let expected = reference(&data, csv);
                let (ends, consumed) = scan(&data, csv, usize::MAX);
                assert_eq!(
                    ends[..],
                    expected[..ends.len()],
                    "{:?}",
                    String::from_utf8_lossy(&data)
                );
                assert_eq!(consumed, ends.last().map_or(0, |end| end + 1));
                stopped_early += usize::from(ends.len() < expected.len());
                total += 1;
                if csv.is_none() {
                    assert_eq!(ends, expected);
                }
            }
        }
        // Stray quotes must stop the scan in some cases, but not in most.
        assert!(
            stopped_early > 0 && stopped_early < total / 2,
            "{stopped_early} of {total}"
        );
    }

    #[test]
    fn complete_lines_takes_whole_quoted_records_and_stops_at_max() {
        let csv = Some(CsvSyntax {
            separator: b',',
            quote: Some(b'"'),
        });
        let row = b"1,Eve,\"{\"\"tier\"\":\"\"free\"\",\n\"\"x\"\":1}\"\r\n";
        let data = row.repeat(40);
        let (ends, consumed) = scan(&data, csv, usize::MAX);
        assert_eq!(ends, reference(&data, csv));
        assert_eq!((ends.len(), consumed), (40, data.len()));
        let (ends, consumed) = scan(&data, csv, 3);
        assert_eq!((ends.len(), consumed), (3, 3 * row.len()));
        // A record cut off at the end of the buffer is left for the reader.
        let (ends, consumed) = scan(&data[..data.len() - 5], csv, usize::MAX);
        assert_eq!((ends.len(), consumed), (39, 39 * row.len()));
    }
}
