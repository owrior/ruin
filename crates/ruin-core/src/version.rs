use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// A database server version. Missing components parse as zero, so `16` == `16.0.0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(into = "String", try_from = "String")]
pub struct Version {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl Version {
    pub const fn new(major: u32, minor: u32, patch: u32) -> Self {
        Version { major, minor, patch }
    }

    /// Extracts the first dotted number from free-form text, so both `3.45.1` and
    /// `PostgreSQL 16.2 (Debian 16.2-1) on x86_64` parse.
    pub fn parse(text: &str) -> Option<Self> {
        let start = text.find(|c: char| c.is_ascii_digit())?;
        let digits: String = text[start..].chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
        let mut parts = digits.split('.').filter(|p| !p.is_empty()).map(|p| p.parse::<u32>().ok());
        let major = parts.next()??;
        let minor = parts.next().flatten().unwrap_or(0);
        let patch = parts.next().flatten().unwrap_or(0);
        Some(Version { major, minor, patch })
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

impl FromStr for Version {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Version::parse(s).ok_or_else(|| format!("invalid version `{s}`"))
    }
}

impl From<Version> for String {
    fn from(v: Version) -> String {
        v.to_string()
    }
}

impl TryFrom<String> for Version {
    type Error = String;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.parse()
    }
}

/// A dialect's version-gated features: each feature with the first version that has it.
///
/// ```
/// use ruin_core::version::{FeatureTable, Version};
///
/// #[derive(Clone, Copy, PartialEq)]
/// enum Feature { DropColumn }
///
/// const FEATURES: FeatureTable<Feature> = FeatureTable(&[(Feature::DropColumn, Version::new(3, 35, 0))]);
/// assert!(FEATURES.supports(Feature::DropColumn, Version::new(3, 45, 1)));
/// assert!(!FEATURES.supports(Feature::DropColumn, Version::new(3, 31, 0)));
/// ```
pub struct FeatureTable<F: 'static>(pub &'static [(F, Version)]);

impl<F: PartialEq> FeatureTable<F> {
    pub fn supports(&self, feature: F, version: Version) -> bool {
        self.0.iter().find(|(f, _)| *f == feature).is_some_and(|(_, min)| version >= *min)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_server_version_strings() {
        assert_eq!(Version::parse("3.45.1"), Some(Version::new(3, 45, 1)));
        assert_eq!(Version::parse("16.2 (Debian 16.2-1.pgdg120+2)"), Some(Version::new(16, 2, 0)));
        assert_eq!(Version::parse("PostgreSQL 14.11 on x86_64"), Some(Version::new(14, 11, 0)));
        assert_eq!(Version::parse("8.0.36-0ubuntu0.22.04.1"), Some(Version::new(8, 0, 36)));
        assert_eq!(Version::parse("17"), Some(Version::new(17, 0, 0)));
        assert_eq!(Version::parse("no digits"), None);
    }

    #[test]
    fn orders_numerically() {
        assert!(Version::new(3, 9, 0) < Version::new(3, 35, 0));
        assert!(Version::new(10, 0, 0) > Version::new(9, 6, 24));
    }

    #[test]
    fn round_trips_through_serde_as_string() {
        let v = Version::new(16, 2, 0);
        let json = serde_json::to_string(&v).unwrap();
        assert_eq!(json, "\"16.2.0\"");
        assert_eq!(serde_json::from_str::<Version>(&json).unwrap(), v);
    }
}
