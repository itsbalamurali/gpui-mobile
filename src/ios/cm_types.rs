//! CoreMedia value types with objc2 encodings, for the packages that pass them
//! to AVFoundation by value.

use objc2::encode::{Encode, Encoding, RefEncode};

/// CoreMedia's `CMTime`: `value / timescale` seconds.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct CMTime {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}

unsafe impl Encode for CMTime {
    const ENCODING: Encoding = Encoding::Struct(
        // CMTime is an anonymous `typedef struct`, so the runtime encodes it
        // as `{?=qiIq}`; a named struct fails objc2's debug-build check.
        "?",
        &[
            Encoding::LongLong,
            Encoding::Int,
            Encoding::UInt,
            Encoding::LongLong,
        ],
    );
}

unsafe impl RefEncode for CMTime {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Self::ENCODING);
}

impl CMTime {
    const FLAGS_VALID: u32 = 1;
    const FLAGS_INFINITE: u32 = 4 | 8;

    pub(crate) fn from_millis(ms: u64) -> Self {
        Self {
            value: ms as i64,
            timescale: 1000,
            flags: Self::FLAGS_VALID,
            epoch: 0,
        }
    }

    /// Whole milliseconds; 0 for an invalid, infinite or negative time.
    pub(crate) fn as_millis(self) -> u64 {
        if self.flags & Self::FLAGS_VALID == 0
            || self.flags & Self::FLAGS_INFINITE != 0
            || self.timescale <= 0
        {
            return 0;
        }
        let ms = i128::from(self.value) * 1000 / i128::from(self.timescale);
        ms.clamp(0, i128::from(u64::MAX)) as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn time(value: i64, timescale: i32, flags: u32) -> CMTime {
        CMTime {
            value,
            timescale,
            flags,
            epoch: 0,
        }
    }

    #[test]
    fn encodes_as_the_runtime_reports() {
        assert!(CMTime::ENCODING.equivalent_to_str("{?=qiIq}"));
    }

    #[test]
    fn millis_round_trip() {
        assert_eq!(CMTime::from_millis(1234).as_millis(), 1234);
    }

    #[test]
    fn as_millis_keeps_exact_milliseconds() {
        assert_eq!(time(1001, 1000, CMTime::FLAGS_VALID).as_millis(), 1001);
        assert_eq!(time(1_001_001, 1_000_000_000, 1).as_millis(), 1);
    }

    #[test]
    fn as_millis_is_zero_for_times_without_a_finite_value() {
        assert_eq!(time(5, 1, 0).as_millis(), 0, "invalid");
        assert_eq!(time(0, 0, 1 | 4).as_millis(), 0, "+infinity");
        assert_eq!(time(0, 0, 1 | 8).as_millis(), 0, "-infinity");
        assert_eq!(time(5, 0, 1).as_millis(), 0, "zero timescale");
        assert_eq!(time(-5, 1, 1).as_millis(), 0, "negative");
    }
}
