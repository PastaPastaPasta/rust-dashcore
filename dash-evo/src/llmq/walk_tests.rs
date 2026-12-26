//! Core's own cases for the rotation walks (v24.1 `test/llmq_utils_tests.cpp:700-899`).

use std::collections::BTreeSet;

use dash_params::Network;
use dash_primitives::BlockHash;

use super::rotation::*;

/// Core's `StepWalkFixture`: who each quorum has used, and the positions quorum 0 cannot add.
#[derive(Clone)]
struct Fixture {
    used: Vec<Vec<bool>>,
    failing_for_index0: BTreeSet<usize>,
}

impl Fixture {
    fn new(list_size: usize, quorums: usize) -> Self {
        Fixture {
            used: vec![vec![false; list_size]; quorums],
            failing_for_index0: BTreeSet::new(),
        }
    }

    /// Bit `i * list_size + p` of `mask` is position `p` used by quorum `i`.
    fn with_used(list_size: usize, quorums: usize, mask: usize) -> Self {
        let mut fixture = Self::new(list_size, quorums);
        for (i, used) in fixture.used.iter_mut().enumerate() {
            for (p, used) in used.iter_mut().enumerate() {
                *used = mask >> (i * list_size + p) & 1 == 1;
            }
        }
        fixture
    }

    fn failing(mut self, positions: impl IntoIterator<Item = usize>) -> Self {
        self.failing_for_index0.extend(positions);
        self
    }

    fn can_add(&mut self, i: usize, pos: usize) -> bool {
        if self.used[i][pos] || (i == 0 && self.failing_for_index0.contains(&pos)) {
            return false;
        }
        self.used[i][pos] = true;
        true
    }

    fn walk(&mut self, list_size: usize, quarter: usize) -> QuarterWalk {
        let quorums = self.used.len();
        walk_new_quarters(list_size, quorums, quarter, |i, pos| self.can_add(i, pos))
            .expect("fits an int")
    }

    fn legacy_walk(&mut self, list_size: usize, quarter: usize) -> Option<QuarterWalk> {
        let used_counts: Vec<usize> =
            self.used.iter().map(|used| used.iter().filter(|&&u| u).count()).collect();
        walk_legacy_quarters(list_size, quarter, &used_counts, |i, pos| self.can_add(i, pos))
    }
}

#[test]
fn legacy_quarter_walk_pinned() {
    let walk = |list_size, quarter, used: &[usize], rejected: &[usize]| {
        walk_legacy_quarters(list_size, quarter, used, |_, pos| !rejected.contains(&pos))
    };
    // No skips.
    let res = walk(6, 2, &[0, 0], &[]).unwrap();
    assert_eq!(res.quarters, [[0, 1], [2, 3]]);
    assert!(res.skip_list.is_empty());
    assert_eq!(replay_legacy_quarters(5, 3, 2, &[]), [[0, 1], [2, 3], [4, 0]]);
    // A first skip at 0 leaves the second entry absolute.
    let res = walk(8, 4, &[0], &[0, 2, 5]).unwrap();
    assert_eq!(res.quarters, [[1, 3, 4, 6]]);
    assert_eq!(res.skip_list, [0, 2, 3]);
    assert_eq!(replay_legacy_quarters(8, 1, 4, &res.skip_list), res.quarters);
    // The builder stops once no unused candidate is left; the replay pads by wrapping.
    let res = walk(5, 3, &[0, 3], &[]).unwrap();
    assert_eq!(res.quarters, [vec![0, 1, 2], vec![3, 4]]);
    assert!(res.skip_list.is_empty());
    assert_eq!(replay_legacy_quarters(5, 2, 3, &[]), [[0, 1, 2], [3, 4, 0]]);
    // A full pass without progress gives up.
    assert_eq!(walk(3, 2, &[0], &[0, 1, 2]), None);
}

#[test]
fn quarter_walk_roundtrip_exhaustive() {
    for list_size in 0..=5usize {
        for quorums in 1..=3usize {
            // Core's five positions in three quorums are 2^20 cases a quarter size; its last
            // list size is sampled here.
            let stride = if list_size * quorums > 12 {
                37
            } else {
                1
            };
            for quarter in 1..=2 {
                for used in (0..1usize << (list_size * quorums)).step_by(stride) {
                    for fail in 0..1usize << list_size {
                        let mut f = Fixture::with_used(list_size, quorums, used)
                            .failing((0..list_size).filter(|p| fail >> p & 1 == 1));
                        let walk = f.walk(list_size, quarter);
                        assert_eq!(
                            replay_new_quarters(list_size, quorums, quarter, &walk.skip_list)
                                .as_ref(),
                            Some(&walk.quarters)
                        );
                        assert!(walk.skip_list.len() <= 2 * list_size * quorums);
                        assert_eq!(walk.quarters.len(), quorums);
                        for (i, q) in walk.quarters.iter().enumerate() {
                            assert!(q.len() <= quarter);
                            assert_eq!(q.iter().collect::<BTreeSet<_>>().len(), q.len());
                            // A short quarter took everyone it could.
                            assert!(
                                q.len() == quarter
                                    || (0..list_size).all(|p| f.used[i][p]
                                        || (i == 0 && f.failing_for_index0.contains(&p)))
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn quarter_walk_collision_case() {
    // The legacy encoding records skips [0] for both of these.
    let mut index1_has_0 = Fixture::with_used(1, 2, 0b10);
    let a = index1_has_0.walk(1, 1);
    assert_eq!(a.quarters, [vec![0], vec![]]);
    let mut index0_has_0 = Fixture::with_used(1, 2, 0b01);
    let b = index0_has_0.walk(1, 1);
    assert_eq!(b.quarters, [vec![], vec![0]]);
    assert_ne!(a.skip_list, b.skip_list);
    for walk in [a, b] {
        assert_eq!(replay_new_quarters(1, 2, 1, &walk.skip_list), Some(walk.quarters));
    }
}

#[test]
fn quarter_walk_short_and_empty() {
    let walk = Fixture::new(5, 1).failing([1, 2, 3]).walk(5, 3);
    assert_eq!(walk.quarters, [[0, 4]]);
    assert_eq!(replay_new_quarters(5, 1, 3, &walk.skip_list), Some(walk.quarters));

    let walk = Fixture::new(0, 3).walk(0, 2);
    assert_eq!(walk.quarters, [[0usize; 0]; 3]);
    assert!(walk.skip_list.is_empty());
    assert_eq!(replay_new_quarters(0, 3, 2, &[]), Some(walk.quarters));
}

#[test]
fn quarter_walk_replay_rejects_malformed() {
    let replay = |skips: &[i32]| replay_new_quarters(4, 2, 2, skips);
    assert_eq!(replay(&[-1]), None);
    assert_eq!(replay(&[0, 0]), None);
    assert_eq!(replay(&[3, -1]), None);
    assert_eq!(replay(&[0, i32::MAX, 1]), None);
    // A trailing entry the walk never reaches.
    assert!(replay(&[1]).is_some());
    assert_eq!(replay(&[1; 10]), None);
    let mut skips = Fixture::new(4, 2).failing([1]).walk(4, 2).skip_list;
    assert!(!skips.is_empty());
    assert!(replay(&skips).is_some());
    skips.push(1000);
    assert_eq!(replay(&skips), None);
    // Wrapping within a quarter would repeat a position, which the walk never does.
    assert_eq!(replay_new_quarters(2, 1, 3, &[]), None);
    assert_eq!(replay_new_quarters(3, 1, 3, &[1]), None);
    assert_eq!(replay_new_quarters(2, 1, 2, &[]), Some(vec![vec![0, 1]]));
    // A list no walk over an empty masternode list wrote.
    assert_eq!(replay_new_quarters(0, 2, 1, &[0]), None);
}

#[test]
fn quarter_walk_legacy_skip_list() {
    // Wherever the legacy walk fills every quarter, the step walk selects the same positions and
    // gives the skip list the legacy walk stores, wrapped lists included, where the legacy replay
    // can rebuild something else.
    let (mut full, mut lossy) = (0, 0);
    for list_size in 1..=5usize {
        for quorums in 1..=3usize {
            for quarter in 1..=2 {
                for used in 0..1usize << (list_size * quorums) {
                    let mut f = Fixture::with_used(list_size, quorums, used);
                    let Some(legacy) = f
                        .clone()
                        .legacy_walk(list_size, quarter)
                        .filter(|walk| walk.quarters.iter().all(|q| q.len() == quarter))
                    else {
                        continue;
                    };
                    full += 1;
                    let walk = f.walk(list_size, quarter);
                    assert_eq!(walk.quarters, legacy.quarters);
                    assert_eq!(legacy_skip_list_for_walk(list_size, &walk), legacy.skip_list);
                    let replayed =
                        replay_legacy_quarters(list_size, quorums, quarter, &legacy.skip_list);
                    lossy += usize::from(replayed != legacy.quarters);
                }
            }
        }
    }
    assert!(full > 0 && lossy > 0);

    // The smallest lossy case: the only skip is position 0 on the second pass, which the legacy
    // replay takes on the first.
    let walk = Fixture::with_used(3, 2, 0b001_000).walk(3, 2);
    assert_eq!(walk.quarters, [[0, 1], [2, 1]]);
    let legacy = legacy_skip_list_for_walk(3, &walk);
    assert_eq!(legacy, [0]);
    assert_eq!(replay_legacy_quarters(3, 2, 2, &legacy), [[1, 2], [0, 1]]);
}

#[test]
fn legacy_cycles_are_testnets_alone() {
    let first: BlockHash =
        "000000c2b743330194753dd04612d315c6d6fa82bb2dd8133390d322665652a8".parse().unwrap();
    // The proof of work's zeros are the hash's last bytes.
    assert_eq!((first.as_bytes()[0], first.as_bytes()[31]), (0xa8, 0));
    let last: BlockHash =
        "0000017466c3129af87638058f3abc27096061a8b06d0894095ad7b640f46c79".parse().unwrap();
    for hash in [first, last] {
        assert!(is_legacy_rotation_cycle(Network::Testnet3, &hash));
        assert!(!is_legacy_rotation_cycle(Network::Main, &hash));
    }
    assert!(!is_legacy_rotation_cycle(Network::Testnet3, &BlockHash::from([1; 32])));
}
