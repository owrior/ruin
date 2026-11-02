//! Which project and environment a database belongs to.
//!
//! A URL in `ruin.toml` that points at the wrong database (a teammate's, a shared one, prod from
//! a staging config) is otherwise only noticed when a plan proposes dropping someone else's
//! tables. So when `ruin.toml` names a `project`, the first apply *claims* the database: it
//! records the project and the environment in `_ruin_meta`, and every later plan and apply
//! compares them with the configuration in use, refusing a mismatch. Each apply also records who
//! ran it and from which checkout, so a plan that would drop or rebuild objects in a database
//! someone else applied to last can say so (environment names alone don't tell per-engineer
//! databases apart: everyone's is `dev`).
//!
//! The front end decides policy (overrides, what to print); this module holds the record and the
//! comparisons.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::dialect::Database;
use crate::error::{Error, Result};
use crate::state::META_TABLE;

const IDENTITY_KEY: &str = "identity";

/// The project and environment a run targets, or a database was claimed by. `env` is `None` when
/// a database is used through `--url` alone: then only the project is compared.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claim {
    pub project: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
}

impl Claim {
    /// `tessera/dev`, or `tessera` without an environment.
    pub fn short(&self) -> String {
        match &self.env {
            Some(env) => format!("{}/{env}", self.project),
            None => self.project.clone(),
        }
    }
}

impl fmt::Display for Claim {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.env {
            Some(env) => write!(f, "project {}, env {env}", self.project),
            None => write!(f, "project {}", self.project),
        }
    }
}

/// Who did something to the database, from where, and when.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stamp {
    /// The environment used, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
    /// `user@host`.
    pub by: String,
    /// The checkout: the absolute path of the `ruin.toml` used, else the working directory.
    pub from: String,
    /// UTC, RFC 3339 (`2026-11-01T10:02:03Z`).
    pub at: String,
}

impl Stamp {
    /// Whether this and `other` came from the same person and checkout.
    pub fn same_checkout(&self, other: &Stamp) -> bool {
        self.by == other.by && self.from == other.from
    }

    /// `from <path> by <user@host> at <time>`.
    pub fn describe(&self) -> String {
        format!("from {} by {} at {}", self.from, self.by, display_time(&self.at))
    }
}

/// `2026-11-01T10:02:03Z` as `2026-11-01 10:02 UTC`; anything else as it is.
pub fn display_time(at: &str) -> String {
    match (at.get(..10), at.get(11..16)) {
        (Some(date), Some(time)) if at.ends_with('Z') && at.as_bytes().get(10) == Some(&b'T') => {
            format!("{date} {time} UTC")
        }
        _ => at.to_string(),
    }
}

/// The record in `_ruin_meta`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub project: String,
    /// The environment that claimed the database (`None` if only `--url` was ever used).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
    /// The apply that claimed it.
    pub claimed: Stamp,
    /// The most recent apply.
    pub last_applied: Stamp,
}

impl Identity {
    pub fn claim(&self) -> Claim {
        Claim { project: self.project.clone(), env: self.env.clone() }
    }
}

/// How a database's record disagrees with the run's target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mismatch {
    /// Another project's database.
    Project { recorded: Claim, target: Claim },
    /// This project's, but claimed by another environment.
    Env { recorded: Claim, target: Claim },
}

/// Compares a database's record with the run's target. Nothing recorded, or no environment on
/// either side, is not a mismatch (applying claims what is missing).
pub fn check(recorded: Option<&Identity>, target: &Claim) -> Option<Mismatch> {
    let recorded = recorded?;
    if recorded.project != target.project {
        return Some(Mismatch::Project { recorded: recorded.claim(), target: target.clone() });
    }
    match (&recorded.env, &target.env) {
        (Some(have), Some(want)) if have != want => {
            Some(Mismatch::Env { recorded: recorded.claim(), target: target.clone() })
        }
        _ => None,
    }
}

/// The record to write after an apply by `stamp` targeting `target`. A database's first apply
/// (or one overriding a mismatch) claims it; later ones only update `last_applied`. An
/// environment is filled in when the claim had none, and kept when the run has none (`--url`).
pub fn after_apply(recorded: Option<&Identity>, target: &Claim, stamp: &Stamp) -> Identity {
    let fresh = || Identity {
        project: target.project.clone(),
        env: target.env.clone(),
        claimed: stamp.clone(),
        last_applied: stamp.clone(),
    };
    let Some(recorded) = recorded else { return fresh() };
    if recorded.project != target.project {
        return fresh();
    }
    let env = target.env.clone().or_else(|| recorded.env.clone());
    let claimed = if env == recorded.env { recorded.claimed.clone() } else { stamp.clone() };
    Identity { project: recorded.project.clone(), env, claimed, last_applied: stamp.clone() }
}

/// What a saved plan was made for: the target, and the database's claim at the time. Applying
/// it refuses if the claim changed since (see [`crate::Plan::verify_identity`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanIdentity {
    pub target: Claim,
    #[serde(default)]
    pub recorded: Option<Claim>,
}

pub fn read(db: &mut dyn Database) -> Result<Option<Identity>> {
    match db.read_meta(IDENTITY_KEY)? {
        None => Ok(None),
        Some(json) => serde_json::from_str(&json)
            .map(Some)
            .map_err(|e| Error::Database(format!("corrupt {META_TABLE}.{IDENTITY_KEY}: {e}"))),
    }
}

pub fn write(db: &mut dyn Database, identity: &Identity) -> Result<()> {
    let json = serde_json::to_string(identity).expect("identity serializes");
    db.write_meta(IDENTITY_KEY, &json)
}

/// `secs` since the Unix epoch as `YYYY-MM-DDTHH:MM:SSZ`.
pub fn rfc3339(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamp(by: &str, from: &str) -> Stamp {
        Stamp { env: Some("dev".into()), by: by.into(), from: from.into(), at: "2026-11-01T10:02:03Z".into() }
    }

    fn claim(project: &str, env: Option<&str>) -> Claim {
        Claim { project: project.into(), env: env.map(Into::into) }
    }

    #[test]
    fn mismatches() {
        let rec = after_apply(None, &claim("tessera", Some("dev")), &stamp("a@h", "/a/ruin.toml"));
        assert_eq!(check(Some(&rec), &claim("tessera", Some("dev"))), None);
        assert_eq!(check(Some(&rec), &claim("tessera", None)), None, "--url compares the project only");
        assert!(matches!(check(Some(&rec), &claim("tessera", Some("prod"))), Some(Mismatch::Env { .. })));
        assert!(matches!(check(Some(&rec), &claim("other", Some("dev"))), Some(Mismatch::Project { .. })));
        assert_eq!(check(None, &claim("tessera", Some("dev"))), None);
    }

    #[test]
    fn applies_keep_the_claim_and_update_the_last_apply() {
        let a = stamp("a@h", "/a/ruin.toml");
        let b = stamp("b@h", "/b/ruin.toml");
        let rec = after_apply(None, &claim("tessera", None), &a);
        assert_eq!(rec.env, None);
        // An environment fills in a claim made through --url, and counts as claiming.
        let rec = after_apply(Some(&rec), &claim("tessera", Some("dev")), &b);
        assert_eq!((rec.env.as_deref(), &rec.claimed, &rec.last_applied), (Some("dev"), &b, &b));
        // --url keeps it.
        let rec = after_apply(Some(&rec), &claim("tessera", None), &a);
        assert_eq!((rec.env.as_deref(), &rec.claimed, &rec.last_applied), (Some("dev"), &b, &a));
        assert!(!rec.last_applied.same_checkout(&b));
        // Reclaiming for another project starts over.
        let rec = after_apply(Some(&rec), &claim("other", None), &a);
        assert_eq!((rec.project.as_str(), rec.env, &rec.claimed), ("other", None, &a));
    }

    #[test]
    fn timestamps() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(rfc3339(1_793_527_323), "2026-11-01T10:02:03Z");
        assert_eq!(display_time("2026-11-01T10:02:03Z"), "2026-11-01 10:02 UTC");
        assert_eq!(display_time("yesterday"), "yesterday");
    }
}
