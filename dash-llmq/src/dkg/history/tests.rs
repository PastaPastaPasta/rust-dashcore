//! Core's unit tests of the signing-history vote (`src/test/llmq_dkg_tests.cpp`, v24.1.0-rc.3),
//! and of the operator's summary (dashpay/dash#8207).

use super::*;

fn who(n: u8) -> ProTxHash {
    ProTxHash::from([n; 32])
}

fn records(list: &[(i32, bool)]) -> Vec<SigningRecord> {
    list.iter()
        .map(|&(quorum_height, signed)| SigningRecord {
            quorum_height,
            signed,
        })
        .collect()
}

#[test]
fn commitments_count_after_registration_and_revival_only() {
    let all = records(&[(99, false), (100, true), (101, false), (102, true)]);
    let count = |since: Option<i32>| {
        let history = SigningHistory {
            records: Arc::new(BTreeMap::from([(who(1), all.clone())])),
            since: since.map(|h| (who(1), h)).into_iter().collect(),
        };
        let counts = history.counts(&who(1));
        let summary = history.summary(&who(1), -1);
        assert_eq!(summary.cutoff_height, since.unwrap_or(-1));
        assert_eq!((summary.valid, summary.signed), (counts.valid, counts.signed));
        (counts.valid, counts.signed)
    };
    assert_eq!(count(Some(99)), (3, 2));
    assert_eq!(count(Some(100)), (2, 1));
    assert_eq!(count(Some(101)), (1, 1));
    assert_eq!(count(Some(102)), (0, 0));
    assert_eq!(count(None), (0, 0), "not in the list at the quorum base");
    let known = SigningHistory {
        since: BTreeMap::from([(who(1), 0)]),
        ..SigningHistory::default()
    };
    assert_eq!(known.counts(&who(1)), SigningCounts::default(), "no record");
}

#[test]
fn a_quarter_or_less_of_six_or_more_is_insufficient() {
    for (valid, signed, expected) in [
        (0, 0, false),
        (5, 0, false),
        (6, 0, true),
        (6, 1, true),
        (6, 2, false),
        (7, 2, false),
        (8, 2, true),
        (8, 3, false),
    ] {
        let counts = SigningCounts {
            valid,
            signed,
        };
        assert_eq!(counts.insufficient(), expected, "{counts:?}");
    }
}

#[test]
fn votes_that_would_leave_too_few_members_are_dropped() {
    let silent = [who(3), who(6)];
    let members: Vec<ProTxHash> = (1..=8).map(who).collect();
    let history = SigningHistory {
        records: Arc::new(
            members
                .iter()
                .map(|m| {
                    let signed = !silent.contains(m);
                    (*m, records(&(1..=6).map(|h| (h, signed)).collect::<Vec<_>>()))
                })
                .collect(),
        ),
        since: members.iter().map(|m| (*m, 0)).collect(),
    };
    let counts = SigningCounts {
        valid: 6,
        signed: 0,
    };
    let both = HistoryVotes::Cast(silent.iter().map(|m| (*m, counts)).collect());
    assert_eq!(history.votes(&members, 6), both);
    assert_eq!(history.votes(&members, 7), HistoryVotes::Dropped(2));
    // A member already voted bad does not count, which leaves one fewer to form the quorum.
    assert_eq!(history.votes(&members[..7], 6), HistoryVotes::Dropped(2));
    let none = HistoryVotes::Cast(BTreeMap::new());
    assert_eq!(history.votes(&members[..2], 6), none, "nothing to drop");
}

/// A case's name, its records, the height until which they expire, the commitments (valid,
/// signed, unsigned since the last signed one) and the flags (voted bad, one miss from it, voted
/// bad after expiry, at risk).
type SummaryCase = (&'static str, &'static [(i32, bool)], i32, (usize, usize, usize), [bool; 4]);

/// Core's `signing_history_summary_recent_unsigned_and_risk`.
#[test]
fn the_summary_says_who_is_at_risk() {
    const S: bool = true;
    const U: bool = false;
    let ahead = signing_history_expiring_until(4584);
    assert_eq!(ahead, 4584 - 4032 + 576);
    let cases: &[SummaryCase] = &[
        ("no history", &[], -1, (0, 0, 0), [false, false, false, false]),
        (
            "same height, signed first",
            &[(100, S), (100, U), (100, U)],
            -1,
            (3, 1, 0),
            [false, false, false, false],
        ),
        (
            "same height, signed last",
            &[(100, U), (100, U), (100, S)],
            -1,
            (3, 1, 0),
            [false, false, false, false],
        ),
        (
            "records out of height order",
            &[(30, S), (10, U), (40, U), (20, U)],
            -1,
            (4, 1, 1),
            [false, false, false, false],
        ),
        (
            "never signed, two so far",
            &[(10, U), (20, U)],
            -1,
            (2, 0, 2),
            [false, false, false, true],
        ),
        (
            "streak reset by a signed one",
            &[(10, U), (20, U), (30, S), (40, U)],
            -1,
            (4, 1, 1),
            [false, false, false, false],
        ),
        (
            "under half signed",
            &[(10, U), (20, U), (30, U), (40, U), (50, S), (60, S), (70, S)],
            -1,
            (7, 3, 0),
            [false, false, false, true],
        ),
        (
            "exactly half signed",
            &[(10, U), (20, U), (30, U), (40, S), (50, S), (60, S)],
            -1,
            (6, 3, 0),
            [false, false, false, false],
        ),
        (
            "voted bad is not at risk",
            &[(10, S), (20, U), (30, U), (40, U), (50, U), (60, U)],
            -1,
            (6, 1, 5),
            [true, false, false, false],
        ),
        (
            "one miss from voted bad",
            &[(10, U), (20, U), (30, U), (40, U), (50, S)],
            -1,
            (5, 1, 0),
            [false, true, false, true],
        ),
        (
            "expiry without lookahead",
            &[
                (10, S),
                (20, S),
                (30, S),
                (40, S),
                (50, U),
                (60, U),
                (70, U),
                (80, U),
                (90, S),
                (100, U),
            ],
            -1,
            (10, 5, 1),
            [false, false, false, false],
        ),
        (
            "expiry with lookahead",
            &[
                (10, S),
                (20, S),
                (30, S),
                (40, S),
                (50, U),
                (60, U),
                (70, U),
                (80, U),
                (90, S),
                (100, U),
            ],
            40,
            (10, 5, 1),
            [false, true, true, true],
        ),
        (
            "expiry crosses the threshold on the way",
            &[
                (576, S),
                (576, S),
                (576, S),
                (576, S),
                (600, U),
                (624, U),
                (648, U),
                (672, U),
                (696, U),
                (720, U),
                (3000, S),
                (3024, S),
            ],
            ahead,
            (12, 6, 0),
            [false, true, true, true],
        ),
        (
            "expiry and one more miss together",
            &[
                (576, S),
                (576, S),
                (576, S),
                (600, U),
                (624, U),
                (648, U),
                (672, U),
                (696, U),
                (3000, S),
                (3024, S),
            ],
            ahead,
            (10, 5, 0),
            [false, true, false, true],
        ),
    ];
    for &(name, list, until, commitments, flags) in cases {
        let history = SigningHistory {
            records: Arc::new(BTreeMap::from([(who(1), records(list))])),
            since: BTreeMap::from([(who(1), 0)]),
        };
        let got = history.summary(&who(1), until);
        assert_eq!((got.valid, got.signed, got.recent_unsigned), commitments, "{name}");
        let risk =
            [got.voted_bad, got.one_miss_from_voted_bad, got.voted_bad_after_expiry, got.at_risk()];
        assert_eq!(risk, flags, "{name}");
    }
}
