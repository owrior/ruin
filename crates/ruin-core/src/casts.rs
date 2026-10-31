//! What converting existing values from one column type to another does to them.
//!
//! The classification is dialect-neutral and errs on the side of caution: engines either convert
//! a value exactly, refuse it (the statement fails), or silently truncate/round it. Postgres'
//! explicit `USING col::type` casts and MySQL's `MODIFY COLUMN` round decimals and (Postgres)
//! truncate strings, so those count as data loss. SQLite rebuilds copy values unchanged and are
//! not classified here.

use crate::types::LogicalType;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CastSafety {
    /// Every value converts exactly (widening).
    Safe,
    /// Values that don't fit make the statement fail; nothing is changed silently.
    MayFail(String),
    /// Values are silently truncated or rounded.
    Lossy(String),
}

/// Characters a value of `ty` takes as text at most, where that is bounded.
fn text_width(ty: &LogicalType) -> Option<u32> {
    match ty {
        LogicalType::Int { bits: 16 } => Some(6),
        LogicalType::Int { bits: 32 } => Some(11),
        LogicalType::Int { .. } => Some(20),
        LogicalType::Bool => Some(5),
        LogicalType::Date => Some(10),
        LogicalType::Uuid => Some(36),
        LogicalType::Varchar { len } => *len,
        LogicalType::Char { len } => Some(len.unwrap_or(1)),
        _ => None,
    }
}

/// Decimal digits an integer of `bits` needs.
fn int_digits(bits: u8) -> u32 {
    match bits {
        16 => 5,
        32 => 10,
        _ => 19,
    }
}

/// `(precision, scale)` of a bounded decimal; `numeric(p)` has scale 0. `None`: unbounded.
fn decimal_bounds(precision: Option<u8>, scale: Option<u8>) -> Option<(u32, u32)> {
    precision.map(|p| (u32::from(p), u32::from(scale.unwrap_or(0))))
}

pub fn classify_cast(from: &LogicalType, to: &LogicalType) -> CastSafety {
    use CastSafety::*;
    use LogicalType as T;
    let lossy = |what: &str| Lossy(what.to_string());
    let may_fail = |what: &str| MayFail(what.to_string());
    let convert = || may_fail("fails if an existing value does not convert");
    if from == to {
        return Safe;
    }
    match (from, to) {
        (T::Native(a), T::Native(b)) if a.eq_ignore_ascii_case(b) => Safe,

        (T::Int { bits: a }, T::Int { bits: b }) if b >= a => Safe,
        (T::Int { .. }, T::Int { .. }) => may_fail("fails if a value is out of range"),
        (T::Int { bits }, T::Decimal { precision, scale }) => match decimal_bounds(*precision, *scale) {
            Some((p, s)) if p.saturating_sub(s) < int_digits(*bits) => {
                may_fail("fails if a value has too many digits")
            }
            _ => Safe,
        },
        (T::Int { bits }, T::Float { bits: f }) if (*f == 64 && *bits <= 32) || (*f == 32 && *bits <= 16) => {
            Safe
        }
        (T::Int { .. }, T::Float { .. }) => lossy("large values are rounded"),

        (T::Float { bits: a }, T::Float { bits: b }) if b >= a => Safe,
        (T::Float { .. }, T::Float { .. }) => lossy("values lose precision"),
        (T::Float { .. }, T::Int { .. }) => lossy("fractions are rounded away"),
        (T::Float { .. }, T::Decimal { precision: None, .. }) => Safe,
        (T::Float { .. }, T::Decimal { .. }) => lossy("values are rounded to the new scale"),

        (T::Decimal { precision, scale }, T::Int { bits }) => match decimal_bounds(*precision, *scale) {
            Some((p, 0)) if p <= int_digits(*bits) => Safe,
            Some((_, 0)) => may_fail("fails if a value is out of range"),
            _ => lossy("fractions are rounded away"),
        },
        (T::Decimal { precision: p1, scale: s1 }, T::Decimal { precision: p2, scale: s2 }) => {
            match (decimal_bounds(*p1, *s1), decimal_bounds(*p2, *s2)) {
                (_, None) => Safe,
                (None, Some(_)) => lossy("values are rounded to the new scale"),
                (Some((_, s1)), Some((_, s2))) if s2 < s1 => lossy("values are rounded to the new scale"),
                (Some((p1, s1)), Some((p2, s2))) if p2.saturating_sub(s2) < p1.saturating_sub(s1) => {
                    may_fail("fails if a value has too many integer digits")
                }
                _ => Safe,
            }
        }
        (T::Decimal { precision, scale }, T::Float { bits }) => {
            let exact = if *bits == 64 { 15 } else { 6 };
            match decimal_bounds(*precision, *scale) {
                Some((p, _)) if p <= exact => Safe,
                _ => lossy("values lose precision"),
            }
        }

        // To text: bounded only by the target length.
        (_, T::Text | T::Varchar { len: None }) if !matches!(from, T::Bytes | T::Native(_)) => Safe,
        (_, T::Varchar { len: Some(n) } | T::Char { len: Some(n) })
            if text_width(from).is_some_and(|w| w <= *n) && !matches!(from, T::Bytes | T::Native(_)) =>
        {
            Safe
        }
        (_, T::Char { len: None }) if text_width(from).is_some_and(|w| w <= 1) => Safe,
        (_, T::Varchar { len: Some(_) } | T::Char { .. }) if !matches!(from, T::Bytes | T::Native(_)) => {
            lossy("longer values are truncated")
        }

        (T::Timestamp { tz: true }, T::Timestamp { tz: false }) => {
            lossy("values lose their UTC offset (converted to the session time zone)")
        }
        (T::Timestamp { tz: false }, T::Timestamp { tz: true }) => {
            may_fail("values are read as times in the session time zone")
        }
        (T::Timestamp { .. }, T::Date) => lossy("the time of day is dropped"),
        (T::Timestamp { .. }, T::Time) => lossy("the date is dropped"),
        (T::Date, T::Timestamp { .. }) => Safe,

        _ => convert(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use LogicalType as T;

    fn safety(from: T, to: T) -> &'static str {
        match classify_cast(&from, &to) {
            CastSafety::Safe => "safe",
            CastSafety::MayFail(_) => "may fail",
            CastSafety::Lossy(_) => "lossy",
        }
    }

    const fn dec(p: u8, s: u8) -> T {
        T::Decimal { precision: Some(p), scale: Some(s) }
    }

    const fn vc(n: u32) -> T {
        T::Varchar { len: Some(n) }
    }

    #[test]
    fn widenings_are_safe() {
        for (from, to) in [
            (T::Int { bits: 32 }, T::Int { bits: 64 }),
            (vc(5), vc(20)),
            (vc(5), T::Text),
            (vc(5), T::Varchar { len: None }),
            (T::Float { bits: 32 }, T::Float { bits: 64 }),
            (dec(10, 2), dec(12, 2)),
            (dec(10, 2), dec(12, 4)),
            (dec(10, 2), T::Decimal { precision: None, scale: None }),
            (T::Int { bits: 32 }, T::Text),
            (T::Int { bits: 32 }, vc(11)),
            (T::Int { bits: 64 }, dec(19, 0)),
            (T::Json, T::Text),
            (T::Date, T::Timestamp { tz: false }),
        ] {
            assert_eq!(safety(from.clone(), to.clone()), "safe", "{from} -> {to}");
        }
    }

    #[test]
    fn truncating_and_rounding_is_lossy() {
        for (from, to) in [
            (vc(20), vc(5)),
            (T::Text, vc(5)),
            (T::Text, T::Char { len: None }),
            (dec(10, 4), dec(10, 2)),
            (dec(10, 3), dec(10, 1)),
            (T::Decimal { precision: None, scale: None }, dec(10, 2)),
            (dec(10, 2), T::Int { bits: 64 }),
            (T::Float { bits: 64 }, T::Float { bits: 32 }),
            (T::Float { bits: 64 }, T::Int { bits: 64 }),
            (T::Int { bits: 64 }, T::Float { bits: 64 }),
            (T::Int { bits: 64 }, vc(5)),
            (T::Timestamp { tz: true }, T::Timestamp { tz: false }),
            (T::Timestamp { tz: false }, T::Date),
        ] {
            assert_eq!(safety(from.clone(), to.clone()), "lossy", "{from} -> {to}");
        }
    }

    #[test]
    fn conversions_that_can_only_fail() {
        for (from, to) in [
            (T::Int { bits: 64 }, T::Int { bits: 32 }),
            (T::Text, T::Int { bits: 32 }),
            (dec(10, 2), dec(6, 2)),
            (T::Bool, T::Int { bits: 32 }),
            (T::Bytes, T::Text),
            (T::Enum { name: "a".into() }, T::Enum { name: "b".into() }),
        ] {
            assert_eq!(safety(from.clone(), to.clone()), "may fail", "{from} -> {to}");
        }
    }
}
