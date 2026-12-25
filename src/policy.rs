use crate::report::{Aged, Policy, ViolationKind};
use chrono::{DateTime, Utc};

#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    Compliant { age_days: i64 },
    ExcludedMissing,
    Violation(ViolationKind),
}

/// Validated age thresholds, exemptions and missing-date behavior.
pub struct FreshnessPolicy {
    policy: Policy,
}

impl FreshnessPolicy {
    /// Fails if neither threshold is given, since a policy with no thresholds
    /// can never produce a violation, or if the minimum exceeds the maximum,
    /// since every package would then be flagged.
    pub fn new(policy: &Policy) -> anyhow::Result<Self> {
        if policy.min_age_days.is_none() && policy.max_age_days.is_none() {
            anyhow::bail!("At least one of --min-age-days or --max-age-days must be specified");
        }
        if let (Some(min), Some(max)) = (policy.min_age_days, policy.max_age_days)
            && min > max
        {
            anyhow::bail!("--min-age-days ({min}) must not exceed --max-age-days ({max})");
        }

        Ok(Self {
            policy: policy.clone(),
        })
    }

    /// An entry is `name`, or `name@version` for a single release.
    pub fn is_exempt(&self, name: &str, version: &str) -> bool {
        self.policy
            .exempt
            .iter()
            .any(|entry| entry == name || entry.split_once('@') == Some((name, version)))
    }

    pub fn report_policy(&self) -> &Policy {
        &self.policy
    }

    /// A missing date means crates.io confirmed the version is absent.
    /// Transport failures are handled separately by the caller.
    pub fn evaluate(&self, published: Option<DateTime<Utc>>, now: DateTime<Utc>) -> Decision {
        let Some(published) = published else {
            return if self.policy.exclude_missing {
                Decision::ExcludedMissing
            } else {
                Decision::Violation(ViolationKind::MissingPublishDate {
                    reason: "crates.io did not return this package version".to_string(),
                })
            };
        };

        let age_days = (now - published).num_days();
        let aged = Aged {
            published,
            age_days,
        };
        if self
            .policy
            .min_age_days
            .is_some_and(|min| age_days < min as i64)
        {
            Decision::Violation(ViolationKind::TooNew(aged))
        } else if self
            .policy
            .max_age_days
            .is_some_and(|max| age_days > max as i64)
        {
            Decision::Violation(ViolationKind::TooOld(aged))
        } else {
            Decision::Compliant { age_days }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    #[test]
    fn new_validates_thresholds() {
        // (min, max, expected error message; `None` means accepted)
        let cases = [
            (
                None,
                None,
                Some("At least one of --min-age-days or --max-age-days must be specified"),
            ),
            (Some(7), None, None),
            (None, Some(365), None),
            (Some(30), Some(30), None),
            (
                Some(400),
                Some(30),
                Some("--min-age-days (400) must not exceed --max-age-days (30)"),
            ),
        ];

        for (min, max, expected) in cases {
            let result = FreshnessPolicy::new(&Policy::new(min, max, false, vec![]));
            assert_eq!(
                result.err().map(|e| e.to_string()).as_deref(),
                expected,
                "min={min:?} max={max:?}"
            );
        }
    }

    #[test]
    fn age_thresholds_are_inclusive_and_independent() {
        use Decision::{Compliant, Violation};
        use ViolationKind::{TooNew, TooOld};

        let now = Utc::now();
        let aged = |age_days| Aged {
            published: now - Duration::days(age_days),
            age_days,
        };
        let cases = [
            (Some(7), None, 7, Compliant { age_days: 7 }),
            (None, Some(365), 365, Compliant { age_days: 365 }),
            (Some(7), None, 6, Violation(TooNew(aged(6)))),
            (None, Some(365), 366, Violation(TooOld(aged(366)))),
            (Some(7), Some(365), 1, Violation(TooNew(aged(1)))),
            (Some(7), Some(365), 400, Violation(TooOld(aged(400)))),
            (Some(7), Some(365), 100, Compliant { age_days: 100 }),
        ];
        for (min, max, age, expected) in cases {
            let policy = FreshnessPolicy::new(&Policy::new(min, max, false, vec![])).unwrap();
            let decision = policy.evaluate(Some(aged(age).published), now);
            assert_eq!(decision, expected, "min={min:?} max={max:?} age={age}");
        }
    }

    #[test]
    fn missing_publish_date_is_unknown_by_default() {
        let now = Utc::now();
        let policy = FreshnessPolicy::new(&Policy::new(Some(7), None, false, vec![])).unwrap();

        assert!(matches!(
            policy.evaluate(None, now),
            Decision::Violation(ViolationKind::MissingPublishDate { .. })
        ));
    }

    #[test]
    fn exclude_missing_suppresses_unknown() {
        let now = Utc::now();
        let policy = FreshnessPolicy::new(&Policy::new(Some(7), None, true, vec![])).unwrap();

        assert_eq!(policy.evaluate(None, now), Decision::ExcludedMissing);
    }

    #[test]
    fn exemptions_are_trimmed_deduplicated_and_sorted() {
        let exempt = [" zeta ", "alpha", "zeta", "beta@1.0.0"]
            .map(String::from)
            .to_vec();
        let policy = FreshnessPolicy::new(&Policy::new(Some(7), None, false, exempt)).unwrap();

        assert_eq!(
            policy.report_policy().exempt,
            ["alpha", "beta@1.0.0", "zeta"]
        );
        assert!(policy.is_exempt("zeta", "1.0.0"));
        assert!(!policy.is_exempt(" zeta ", "1.0.0"));
        assert!(policy.is_exempt("beta", "1.0.0"));
        assert!(!policy.is_exempt("beta", "1.0.1"));
    }
}
