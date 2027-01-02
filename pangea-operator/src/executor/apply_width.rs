use std::num::NonZeroUsize;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub const MAX: usize = 16;
pub const ENV: &str = "PANGEA_MAGMA_APPLY_WIDTH";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApplyWidth {
    Of(NonZeroUsize),
    OutOfRange,
    NotANumber,
}

impl Default for ApplyWidth {
    fn default() -> Self {
        Self::Of(NonZeroUsize::MIN)
    }
}

impl ApplyWidth {
    #[must_use]
    pub fn parse(asked: &str) -> Self {
        let asked = asked.trim();
        let digits = asked.strip_prefix('-').unwrap_or(asked);
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return Self::NotANumber;
        }
        asked
            .parse::<NonZeroUsize>()
            .ok()
            .filter(|n| n.get() <= MAX)
            .map_or(Self::OutOfRange, Self::Of)
    }

    #[must_use]
    pub fn get(self) -> NonZeroUsize {
        match self {
            Self::Of(n) => n,
            Self::OutOfRange | Self::NotANumber => NonZeroUsize::MIN,
        }
    }

    #[must_use]
    pub fn refusal(self) -> Option<String> {
        let why = match self {
            Self::Of(_) => return None,
            Self::OutOfRange => "is out of range",
            Self::NotANumber => "is not a whole number",
        };
        Some(format!(
            "provider_guard.apply_width ({ENV}) {why}; it takes 1 to {MAX}, and an apply stays at 1"
        ))
    }
}

impl Serialize for ApplyWidth {
    fn serialize<S: Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Of(n) => n.serialize(to),
            Self::OutOfRange => 0usize.serialize(to),
            Self::NotANumber => "not a number".serialize(to),
        }
    }
}

impl<'de> Deserialize<'de> for ApplyWidth {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        Ok(match serde_json::Value::deserialize(from)? {
            serde_json::Value::String(s) => Self::parse(&s),
            other => Self::parse(&other.to_string()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(n: usize) -> ApplyWidth {
        ApplyWidth::Of(NonZeroUsize::new(n).unwrap())
    }

    #[test]
    fn one_to_the_bound_is_taken_and_one_is_the_default() {
        assert_eq!(ApplyWidth::default(), of(1));
        for (asked, width) in [("1", 1), (" 4 ", 4), ("16", 16)] {
            assert_eq!(ApplyWidth::parse(asked), of(width));
            assert_eq!(ApplyWidth::parse(asked).refusal(), None);
        }
    }

    #[test]
    fn a_zero_a_number_past_the_bound_and_a_word_are_refused_and_mean_one() {
        for (asked, refused) in [
            ("0", ApplyWidth::OutOfRange),
            ("17", ApplyWidth::OutOfRange),
            ("-4", ApplyWidth::OutOfRange),
            ("99999999999999999999999", ApplyWidth::OutOfRange),
            ("four", ApplyWidth::NotANumber),
            ("4.5", ApplyWidth::NotANumber),
            ("", ApplyWidth::NotANumber),
            ("-", ApplyWidth::NotANumber),
        ] {
            let width = ApplyWidth::parse(asked);
            assert_eq!(width, refused, "{asked}");
            assert_eq!(width.get().get(), 1, "{asked}");
            assert!(width.refusal().unwrap().contains(ENV), "{asked}");
        }
    }

    #[test]
    fn it_survives_being_written_and_read_again() {
        for width in [of(4), ApplyWidth::OutOfRange, ApplyWidth::NotANumber] {
            let text = serde_json::to_string(&width).unwrap();
            assert_eq!(serde_json::from_str::<ApplyWidth>(&text).unwrap(), width);
        }
    }
}
