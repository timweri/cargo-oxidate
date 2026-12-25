use super::*;

fn walked(candidates: &[(&str, i64)], reqs: &[&str]) -> OutcomeKind {
    let candidates: Vec<_> = candidates.iter().map(|&(ver, age)| (v(ver), age)).collect();
    walk(&candidates, || GatheredConstraints {
        constraints: reqs.iter().map(|req| constraint(req)).collect(),
        unverified_dependents: vec![],
    })
}

fn assert_blocked(result: OutcomeKind, newest: &str, requirement: &str) {
    let OutcomeKind::Blocked {
        newest_compliant,
        blocker,
    } = result
    else {
        panic!("expected a blocker, got {result:?}");
    };
    assert_eq!(newest_compliant, newest);
    assert_eq!(blocker.requirement, requirement);
}

#[test]
fn newest_accepted_when_every_constraint_matches() {
    assert_eq!(
        walked(&[("1.3.0", 5), ("1.2.0", 20)], &["^1.2"]),
        suggested("1.3.0", 5, &[])
    );
}

#[test]
fn walk_continues_to_older_version_when_newest_is_rejected() {
    // `~1.1` narrows to the 1.1.x line, so only the oldest candidate
    // satisfies it — the walk must skip past the two newer ones.
    assert_eq!(
        walked(&[("1.3.0", 5), ("1.2.0", 20), ("1.1.0", 40)], &["~1.1"]),
        suggested("1.1.0", 40, &[])
    );
}

#[test]
fn blocked_when_no_candidate_satisfies_every_constraint() {
    assert_blocked(
        walked(&[("1.3.0", 5), ("1.2.0", 20)], &["^2.0"]),
        "1.3.0",
        "^2.0",
    );
}

#[test]
fn blocker_is_the_constraint_that_rejects_every_candidate() {
    // `<=1.3` comes first and rejects the newest candidate, but 1.2.0
    // satisfies it — only `>=1.4.5` makes every downgrade impossible.
    assert_blocked(
        walked(&[("1.4.0", 5), ("1.2.0", 20)], &["<=1.3", ">=1.4.5"]),
        "1.4.0",
        ">=1.4.5",
    );
}

#[test]
fn blocker_falls_back_when_no_single_constraint_blocks_all_candidates() {
    // The block is a genuine combination, so the first constraint that
    // rejects the newest candidate is reported.
    assert_blocked(
        walked(&[("1.4.0", 5), ("1.2.0", 20)], &["^1", "<=1.3", ">=1.4"]),
        "1.4.0",
        "<=1.3",
    );
}

#[test]
fn no_candidate_means_no_downgrade_and_no_dependent_lookups() {
    let result = walk(&[], || unreachable!("gathering may need index requests"));
    assert_eq!(result, OutcomeKind::NoEligibleDowngrade);
}
