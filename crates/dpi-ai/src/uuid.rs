// The time-ordered id generator: `uuidv7` from `utils/uuid.ts`.
//
// The original keeps two pieces of module state and reads the clock and the platform's CSPRNG
// directly. All four are seams here, because every one of them is observable in the id's bytes:
//
//   * `lastOrdinaryTimestamp` is the monotonic floor. A caller that passes no timestamp gets
//     `Math.max(Date.now(), floor)`, and the floor moves to that value; a *supplied* timestamp is
//     used as it stands and leaves the floor alone. So two ids made in the same millisecond are
//     ordered, and a clock that steps backwards does not emit an id that sorts before its
//     predecessor.
//   * `sequence` is a 41-bit counter seeded from the first call's random bytes and incremented on
//     every later call, whatever the timestamp. It occupies the tail of the id, which is why two
//     ids from the same millisecond still differ.
//   * the 16 random bytes are an argument ([`UuidV7::generate`]), so an oracle can pin them and
//     compare the resulting hex byte for byte. Only some of them survive into the id: bytes 1..=5
//     seed the sequence before being overwritten, byte 11 keeps its low bit, and bytes 12..=15 are
//     the trailing random run.
//   * the clock is an argument too (`now_ms`), because `docs/PLAN.md` forbids the library from
//     reading a clock. [`uuidv7`] is the process-global entry point that does read it, for callers
//     that want the original's no-argument call.
//
// The two failures are the original's two `RangeError`s, with their messages verbatim. The
// sequence-exhausted one needs 2^40 increments from the largest reachable seed, so no oracle can
// reach it; the port keeps it for the same reason the original does and its message is copied from
// the source.

use std::fmt;
use std::sync::Mutex;

/// The largest timestamp a uuidv7 can hold: 48 bits of milliseconds.
///
/// `0xffffffffffff`, which is `281474976710655`.
pub const MAX_UUID_V7_TIMESTAMP: f64 = 281_474_976_710_655.0;

/// The largest 41-bit sequence value.
const MAX_SEQUENCE: u64 = (1 << 41) - 1;

/// Why an id could not be generated: the original's two `RangeError`s.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UuidV7Error {
    /// The timestamp was not an integer in `0..=MAX_UUID_V7_TIMESTAMP`.
    TimestampOutOfRange,
    /// The 41-bit sequence reached its maximum, which needs 2^41 generations in one process.
    SequenceExhausted,
}

impl fmt::Display for UuidV7Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            // `UUIDv7 timestamp must be an integer between 0 and ${MAX_UUID_V7_TIMESTAMP}`
            Self::TimestampOutOfRange => write!(
                formatter,
                "UUIDv7 timestamp must be an integer between 0 and {}",
                MAX_UUID_V7_TIMESTAMP as u64
            ),
            // `UUIDv7 generator sequence exhausted`
            Self::SequenceExhausted => formatter.write_str("UUIDv7 generator sequence exhausted"),
        }
    }
}

impl std::error::Error for UuidV7Error {}

/// The generator's state: `lastOrdinaryTimestamp` and `sequence` from the original's module scope.
///
/// The original has exactly one instance, created when the module loads. [`uuidv7`] is that
/// instance here; a test or a host that wants a private id space builds its own.
#[derive(Debug)]
pub struct UuidV7 {
    /// `lastOrdinaryTimestamp`, which starts at `-1` in the original so the first call takes its
    /// own reading.
    last_ordinary_timestamp: f64,
    /// `sequence`: absent until the first call seeds it from that call's random bytes.
    sequence: Option<u64>,
}

impl Default for UuidV7 {
    fn default() -> Self {
        Self::new()
    }
}

impl UuidV7 {
    /// A generator with the original's initial state: no floor and no sequence.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            last_ordinary_timestamp: -1.0,
            sequence: None,
        }
    }

    /// `uuidv7()`: `now_ms` is this call's `Date.now()`, and the monotonic floor applies.
    ///
    /// `random` is the 16 bytes `crypto.getRandomValues` would have produced.
    pub fn generate(&mut self, now_ms: f64, random: [u8; 16]) -> Result<String, UuidV7Error> {
        validate_timestamp(now_ms)?;
        // `Math.max(requestedTimestamp, lastOrdinaryTimestamp)`: the floor only ever moves forward.
        let effective = now_ms.max(self.last_ordinary_timestamp);
        self.last_ordinary_timestamp = effective;
        self.build(effective, random)
    }

    /// `uuidv7(timestampMs)`: a supplied timestamp is preserved for follower ids.
    ///
    /// It is **not** clamped by the floor and does not move it, so a follower id may sort before an
    /// id an ordinary call already emitted. That is the original's behaviour, not an oversight.
    pub fn generate_at(
        &mut self,
        timestamp_ms: f64,
        random: [u8; 16],
    ) -> Result<String, UuidV7Error> {
        validate_timestamp(timestamp_ms)?;
        self.build(timestamp_ms, random)
    }

    /// The sequence step and the byte layout, after the timestamp has been resolved.
    fn build(&mut self, timestamp_ms: f64, mut bytes: [u8; 16]) -> Result<String, UuidV7Error> {
        let sequence = match self.sequence {
            None => {
                // Seeded from bytes 1..=5, five bytes' worth of randomness. Bytes 6.. are rewritten
                // below, so the seed is independent of the timestamp.
                (u64::from(bytes[1]) << 32)
                    | (u64::from(bytes[2]) << 24)
                    | (u64::from(bytes[3]) << 16)
                    | (u64::from(bytes[4]) << 8)
                    | u64::from(bytes[5])
            }
            Some(sequence) => {
                if sequence == MAX_SEQUENCE {
                    return Err(UuidV7Error::SequenceExhausted);
                }
                sequence + 1
            }
        };
        self.sequence = Some(sequence);

        // The 48-bit timestamp, big-endian across bytes 0..=5.
        let timestamp = timestamp_ms as u64;
        for index in (0..6).rev() {
            bytes[index] = ((timestamp >> ((5 - index) * 8)) & 0xff) as u8;
        }
        // Version 7 in the high nibble of byte 6, variant `10` in the top bits of byte 8, and the
        // 41-bit sequence across bytes 6..=11. Byte 11's low bit is the one random bit that
        // survives: `(sequence & 0x7f) << 1 | (bytes[11] & 0x01)`.
        bytes[6] = 0x70 | ((sequence >> 37) & 0x0f) as u8;
        bytes[7] = ((sequence >> 29) & 0xff) as u8;
        bytes[8] = 0x80 | ((sequence >> 23) & 0x3f) as u8;
        bytes[9] = ((sequence >> 15) & 0xff) as u8;
        bytes[10] = ((sequence >> 7) & 0xff) as u8;
        bytes[11] = (((sequence & 0x7f) << 1) as u8) | (bytes[11] & 0x01);

        Ok(format_uuid(&bytes))
    }
}

/// Whether a timestamp is one `uuidv7` accepts: `Number.isInteger` in range.
fn validate_timestamp(timestamp_ms: f64) -> Result<(), UuidV7Error> {
    if timestamp_ms.is_finite()
        && timestamp_ms.fract() == 0.0
        && (0.0..=MAX_UUID_V7_TIMESTAMP).contains(&timestamp_ms)
    {
        Ok(())
    } else {
        Err(UuidV7Error::TimestampOutOfRange)
    }
}

/// `8-4-4-4-12` lowercase hex, the shape the original builds from `byte.toString(16)`.
fn format_uuid(bytes: &[u8; 16]) -> String {
    let mut hex = String::with_capacity(36);
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            hex.push('-');
        }
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

/// The process-global generator, `uuidv7`'s module state.
static GENERATOR: Mutex<UuidV7> = Mutex::new(UuidV7::new());

/// `uuidv7()`: a time-ordered id for the process, from the host clock and the host's randomness.
///
/// The error is reachable only from an out-of-range `Date.now()` (an id cannot be made for a clock
/// before 1970 or after the year 10889) or after 2^41 ids in one process.
pub fn uuidv7() -> Result<String, UuidV7Error> {
    let now_ms = crate::clock::now().get();
    let mut generator = GENERATOR.lock().expect("the uuidv7 state is not poisoned");
    generator.generate(now_ms, host_random_bytes())
}

/// `uuidv7(timestampMs)`: a follower id at a supplied time, from the process's generator.
pub fn uuidv7_at(timestamp_ms: f64) -> Result<String, UuidV7Error> {
    let mut generator = GENERATOR.lock().expect("the uuidv7 state is not poisoned");
    generator.generate_at(timestamp_ms, host_random_bytes())
}

/// Sixteen bytes from the host, standing in for `crypto.getRandomValues`.
///
/// `std` has no CSPRNG and the workspace takes no `rand` dependency, so this mixes the OS-seeded
/// `RandomState` with a counter and the clock: enough that two processes and two calls never pick
/// the same seed, which is the only property the generator relies on (the sequence, not the seed,
/// is what keeps ids distinct within a process).
fn host_random_bytes() -> [u8; 16] {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let state = RandomState::new();
    let mut bytes = [0u8; 16];
    for (index, chunk) in bytes.chunks_mut(8).enumerate() {
        let mut hasher = state.build_hasher();
        hasher.write_u64(counter);
        hasher.write_usize(index);
        chunk.copy_from_slice(&hasher.finish().to_le_bytes());
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_timestamp_error_message_is_the_originals() {
        assert_eq!(
            UuidV7Error::TimestampOutOfRange.to_string(),
            "UUIDv7 timestamp must be an integer between 0 and 281474976710655"
        );
        assert_eq!(
            UuidV7Error::SequenceExhausted.to_string(),
            "UUIDv7 generator sequence exhausted"
        );
    }

    #[test]
    fn an_out_of_range_timestamp_is_refused_before_the_sequence_is_touched() {
        let mut generator = UuidV7::new();
        for bad in [
            -1.0,
            1.5,
            f64::NAN,
            f64::INFINITY,
            MAX_UUID_V7_TIMESTAMP + 1.0,
        ] {
            assert_eq!(
                generator.generate_at(bad, [0; 16]),
                Err(UuidV7Error::TimestampOutOfRange),
                "{bad}"
            );
        }
        // Neither of the failed calls consumed the seed, so this one still seeds it.
        let id = generator.generate_at(0.0, [0; 16]).expect("an id");
        assert_eq!(&id[14..18], "7000");
    }

    #[test]
    fn an_exhausted_sequence_is_refused() {
        // The branch is unreachable through the public call: the largest seed is 2^40 - 1 and the
        // maximum is 2^41 - 1, so reaching it needs 2^40 increments. The state is set directly.
        let mut generator = UuidV7 {
            last_ordinary_timestamp: -1.0,
            sequence: Some(MAX_SEQUENCE),
        };
        assert_eq!(
            generator.generate_at(0.0, [0; 16]),
            Err(UuidV7Error::SequenceExhausted)
        );
    }

    #[test]
    fn the_host_generator_emits_ordered_distinct_ids() {
        let first = uuidv7().expect("an id");
        let second = uuidv7().expect("an id");
        assert_eq!(first.len(), 36);
        assert!(first < second, "{first} !< {second}");
    }
}
