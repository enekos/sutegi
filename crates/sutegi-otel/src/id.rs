use std::cell::Cell;
use std::fmt;
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

/// A 16-byte W3C trace id. The all-zero id is invalid and never generated.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TraceId([u8; 16]);

/// An 8-byte W3C span id. The all-zero id is invalid and never generated.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SpanId([u8; 8]);

impl TraceId {
    pub const fn from_bytes(bytes: [u8; 16]) -> TraceId {
        TraceId(bytes)
    }

    pub const fn to_bytes(self) -> [u8; 16] {
        self.0
    }

    pub fn is_valid(self) -> bool {
        self.0 != [0; 16]
    }

    pub(crate) fn random() -> TraceId {
        loop {
            let mut bytes = [0u8; 16];
            bytes[..8].copy_from_slice(&next_u64().to_be_bytes());
            bytes[8..].copy_from_slice(&next_u64().to_be_bytes());
            let id = TraceId(bytes);
            if id.is_valid() {
                return id;
            }
        }
    }

    /// The low 8 bytes as an integer: the part the ratio sampler compares.
    pub(crate) fn low_u64(self) -> u64 {
        let mut low = [0u8; 8];
        low.copy_from_slice(&self.0[8..]);
        u64::from_be_bytes(low)
    }
}

impl SpanId {
    pub const fn from_bytes(bytes: [u8; 8]) -> SpanId {
        SpanId(bytes)
    }

    pub const fn to_bytes(self) -> [u8; 8] {
        self.0
    }

    pub fn is_valid(self) -> bool {
        self.0 != [0; 8]
    }

    pub(crate) fn random() -> SpanId {
        loop {
            let id = SpanId(next_u64().to_be_bytes());
            if id.is_valid() {
                return id;
            }
        }
    }
}

macro_rules! hex_id {
    ($ty:ident, $len:literal) => {
        impl fmt::Display for $ty {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                for b in self.0 {
                    write!(f, "{b:02x}")?;
                }
                Ok(())
            }
        }

        impl fmt::Debug for $ty {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}({self})", stringify!($ty))
            }
        }

        impl FromStr for $ty {
            type Err = String;

            /// Lowercase hex of exactly the id's width, not all zeros.
            fn from_str(s: &str) -> Result<$ty, String> {
                let id = parse_hex::<$len>(s)
                    .map($ty)
                    .ok_or_else(|| format!("invalid {}: {s:?}", stringify!($ty)))?;
                if id.is_valid() {
                    Ok(id)
                } else {
                    Err(format!("{} must not be all zeros", stringify!($ty)))
                }
            }
        }
    };
}

hex_id!(TraceId, 16);
hex_id!(SpanId, 8);

/// The propagated identity of a span: what crosses a process boundary in a
/// `traceparent` header.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SpanContext {
    pub trace_id: TraceId,
    pub span_id: SpanId,
    pub sampled: bool,
}

/// The W3C header carrying a [`SpanContext`].
pub const TRACEPARENT_HEADER: &str = "traceparent";

impl SpanContext {
    /// Parse a W3C `traceparent` value (`00-<trace>-<span>-<flags>`).
    /// Returns `None` for anything the spec says to discard: wrong lengths,
    /// uppercase hex, version `ff`, all-zero ids, or a version-00 header with
    /// trailing data. Future versions are read for their first four fields.
    pub fn from_traceparent(header: &str) -> Option<SpanContext> {
        let header = header.trim();
        let bytes = header.as_bytes();
        if bytes.len() < 55 {
            return None;
        }
        let version = parse_hex::<1>(header.get(0..2)?)?[0];
        let exact = bytes.len() == 55;
        let extensible = version != 0 && bytes.get(55) == Some(&b'-');
        if version == 0xff || !(exact || extensible) {
            return None;
        }
        if bytes[2] != b'-' || bytes[35] != b'-' || bytes[52] != b'-' {
            return None;
        }
        let trace_id = TraceId(parse_hex::<16>(header.get(3..35)?)?);
        let span_id = SpanId(parse_hex::<8>(header.get(36..52)?)?);
        let flags = parse_hex::<1>(header.get(53..55)?)?[0];
        (trace_id.is_valid() && span_id.is_valid()).then_some(SpanContext {
            trace_id,
            span_id,
            sampled: flags & 1 == 1,
        })
    }

    /// The version-00 `traceparent` header value for this context.
    pub fn traceparent(&self) -> String {
        let flags = if self.sampled { "01" } else { "00" };
        format!("00-{}-{}-{flags}", self.trace_id, self.span_id)
    }
}

fn parse_hex<const N: usize>(s: &str) -> Option<[u8; N]> {
    let digits = s.as_bytes();
    if digits.len() != N * 2 {
        return None;
    }
    let mut out = [0u8; N];
    for (byte, [hi, lo]) in out.iter_mut().zip(digits.as_chunks::<2>().0) {
        *byte = (nibble(*hi)? << 4) | nibble(*lo)?;
    }
    Some(out)
}

fn nibble(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    }
}

thread_local! {
    static RNG: Cell<u64> = Cell::new(seed());
}

/// Ids need uniqueness, not secrecy: a per-thread SplitMix64 seeded once from
/// the OS keeps span creation off the `getrandom` syscall.
fn next_u64() -> u64 {
    RNG.with(|state| {
        let x = state.get().wrapping_add(0x9E37_79B9_7F4A_7C15);
        state.set(x);
        let mut z = x;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    })
}

fn seed() -> u64 {
    if let Ok(bytes) = sutegi_crypto::random_bytes(8)
        && let Ok(arr) = <[u8; 8]>::try_from(bytes.as_slice())
    {
        return u64::from_ne_bytes(arr);
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let local = 0u8;
    (nanos as u64) ^ ((&raw const local) as usize as u64).rotate_left(32)
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";

    #[test]
    fn traceparent_round_trips() {
        let ctx = SpanContext::from_traceparent(VALID).unwrap();
        assert!(ctx.sampled);
        assert_eq!(ctx.trace_id.to_string(), "4bf92f3577b34da6a3ce929d0e0e4736");
        assert_eq!(ctx.span_id.to_string(), "00f067aa0ba902b7");
        assert_eq!(ctx.traceparent(), VALID);
    }

    #[test]
    fn traceparent_rejects_what_the_spec_discards() {
        let bad = [
            "",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7",
            "00-4BF92F3577B34DA6A3CE929D0E0E4736-00f067aa0ba902b7-01",
            "00-00000000000000000000000000000000-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-0000000000000000-01",
            "ff-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01-extra",
            "00_4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            "0x-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e473é-00f067aa0ba902b7-01",
        ];
        for header in bad {
            assert_eq!(SpanContext::from_traceparent(header), None, "{header:?}");
        }
    }

    #[test]
    fn future_versions_keep_the_known_fields() {
        let future = "01-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-00-what-ever";
        let ctx = SpanContext::from_traceparent(future).unwrap();
        assert!(!ctx.sampled);
        assert_eq!(ctx.span_id.to_string(), "00f067aa0ba902b7");
    }

    #[test]
    fn generated_ids_are_valid_and_distinct() {
        let a = TraceId::random();
        let b = TraceId::random();
        assert!(a.is_valid() && b.is_valid());
        assert_ne!(a, b);
        assert_ne!(SpanId::random(), SpanId::random());
    }

    #[test]
    fn ids_parse_from_hex() {
        let id: SpanId = "00f067aa0ba902b7".parse().unwrap();
        assert_eq!(id.to_string(), "00f067aa0ba902b7");
        assert!("0000000000000000".parse::<SpanId>().is_err());
        assert!("00f067aa0ba902b".parse::<SpanId>().is_err());
    }
}
