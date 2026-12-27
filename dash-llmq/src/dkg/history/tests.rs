//! Core's unit tests of the signing-history vote (`src/test/llmq_dkg_tests.cpp`, v24.1.0-rc.3).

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
