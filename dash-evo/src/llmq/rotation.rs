//! DIP24 rotation (LQ1 §3.6, quirk 28): the quarters of the three previous cycles rebuilt from
//! their snapshot rows, the new quarters with their skip list, the snapshot row Core stores, and
//! the v24 predictor.
//!
//! Every function is Core's line for line (v24.1 `llmq/utils.cpp`), including the integer widths
//! of the skip-list codec: its entries are `int`s narrowed from `size_t` arithmetic.
//!
//! v24.1 selects a cycle's new quarters by the step walk, which keeps a quarter it cannot fill
//! as short as it is; the cycles of [`is_legacy_rotation_cycle`] keep the walk they were mined
//! under. Where every quarter is full both walks select the same members and store the same row.

use std::sync::Arc;

use dash_consensus::BlockId;
use dash_consensus::ctx::Deployment;
use dash_params::LlmqType;
use dash_params::{BuriedDeployment, ChainSetup, LlmqParams, Network};
use dash_primitives::BlockHash;
use dash_types::Numeric;

use super::ctx::{LlmqCtx, LlmqError, LlmqSource, SnapshotRows};
use super::members::{MemberError, QuorumMembers, WORK_DIFF_DEPTH};
use super::modifier::{hash_modifier, hash_modifier_from_work_block};
use super::params::dkg_interval;
use super::score::{QuorumModifier, calculate_quorum};
use super::snapshot::{QuorumSnapshot, SnapshotSkipMode};
use super::trace::{MemberEvent, MemberTrace, NoMemberTrace};
use super::view::{MnEntryView, MnListView, ScratchMnList};

/// One cycle's quarters: quarter `i` belongs to the cycle's quorum index `i` (Core's
/// `QuorumQuarter::m_members`).
pub type CycleQuarters<X> = Vec<Vec<X>>;

/// The previous cycles a rotated quorum reads, newest first: H−C, H−2C, H−3C (Core's
/// `PreviousQuorumQuarters::GetCycles()`).
pub const PREVIOUS_CYCLES: usize = 3;

/// `signingActiveQuorumCount` as Core's `size_t`: positive in every context (`LlmqCtx::new`).
fn quorum_count(params: &LlmqParams) -> usize {
    usize::from(params.signing_active_quorum_count)
}

/// `size / 4` as Core's `size_t`.
fn quarter_size(params: &LlmqParams) -> usize {
    usize::from(params.size) / 4
}

/// `std::vector<QuorumMembers>(n)`: `n` empty quarters.
fn empty_quarters<X>(n: usize) -> CycleQuarters<X> {
    (0..n).map(|_| Vec::new()).collect()
}

/// `CalculateQuorum(list, modifier)`: every valid entry of `list`, sorted.
fn sorted_list<L: MnListView>(list: &L, modifier: &QuorumModifier) -> Vec<L::Entry> {
    let mut candidates = Vec::with_capacity(list.counts().total);
    list.for_each(true, &mut |e| candidates.push(e.clone()));
    calculate_quorum(candidates, modifier, 0, false)
}

/// `CalculateQuorum(scratch, modifier)`: every valid entry of a used set, sorted.
fn sorted_scratch<S: ScratchMnList>(set: &S, modifier: &QuorumModifier) -> Vec<S::Entry> {
    let mut candidates = Vec::with_capacity(set.total());
    set.for_each(true, &mut |e| candidates.push(e.clone()));
    calculate_quorum(candidates, modifier, 0, false)
}

/// The work block of `cycle_base`, `cycle_base − 8`. Core's is null below height 8 and
/// dereferenced; that is [`MemberError::Missing`] for `cycle_base` (LQ1a D5, LQ1b D17).
fn work_block<E>(ctx: &LlmqCtx<'_, E>, cycle_base: BlockId) -> Result<BlockId, LlmqError<E>> {
    let height = ctx.height(cycle_base)?;
    let work_height =
        height.checked_sub(WORK_DIFF_DEPTH).ok_or(MemberError::Missing(cycle_base))?;
    ctx.ancestor_below(cycle_base, work_height)
}

/// The skip-list encoder of Core's `BuildNewQuorumQuarterMembers` (quirk 28c): the first index
/// skipped at a non-zero position is pushed absolute and every later one relative to it; until
/// then each index is pushed absolute (a skip at 0 leaves the first unset). Core keeps the
/// indices in `size_t`s and narrows each entry to `int`, so entries wrap and may be negative.
/// [`decode_skip_list`] inverts it.
// Core: v24.1 llmq/utils.cpp:641 WalkLegacyQuarters (skip encoding)
#[derive(Clone, Debug, Default)]
pub struct SkipListEncoder {
    first_skipped: usize,
    skip_list: Vec<i32>,
}

impl SkipListEncoder {
    /// Records a skip at `idx` of the combined list.
    pub fn push(&mut self, idx: usize) {
        if self.first_skipped == 0 {
            self.first_skipped = idx;
            self.skip_list.push(idx as i32);
        } else {
            self.skip_list.push(idx.wrapping_sub(self.first_skipped) as i32);
        }
    }

    /// The encoded list.
    pub fn finish(self) -> Vec<i32> {
        self.skip_list
    }
}

/// Decodes a mode-1 skip list into absolute indices into the combined list (quirk 28c): the
/// first entry is absolute and every later one is relative to it, except that while the first
/// entry is 0 each entry is taken as a new first. Core keeps the first entry in a `size_t`
/// (sign-extended from the `int`) and narrows each sum back to `int`, so the sums wrap.
// Core: v24.1 llmq/utils.cpp:686 ReplayLegacyQuarters (skip decoding)
pub fn decode_skip_list(skip_list: &[i32]) -> Vec<i32> {
    let mut first = 0i32;
    skip_list
        .iter()
        .map(|&s| {
            if first == 0 {
                first = s;
                s
            } else {
                first.wrapping_add(s)
            }
        })
        .collect()
}

/// Positions in the combined list, by quorum index.
pub type QuarterPositions = Vec<Vec<usize>>;

/// Core's `QuarterWalkResult`: what a walk over the combined list chose, and its skip list.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QuarterWalk {
    /// The positions chosen for each quorum's new quarter.
    pub quarters: QuarterPositions,
    /// The skip list in the walk's own encoding.
    pub skip_list: Vec<i32>,
}

/// The walk before v24.1. `used_counts` holds one count per quorum index, and `can_add(i, pos)`
/// records the candidate at `pos` for quorum `i` if it may join. `None` where a full pass adds no
/// one (28e-2).
// Core: v24.1 llmq/utils.cpp:641 WalkLegacyQuarters
pub fn walk_legacy_quarters(
    list_size: usize,
    quarter_size: usize,
    used_counts: &[usize],
    mut can_add: impl FnMut(usize, usize) -> bool,
) -> Option<QuarterWalk> {
    let mut quarters = empty_quarters(used_counts.len());
    let mut skips = SkipListEncoder::default();
    let mut idx = 0usize;
    for (i, (quarter, used_count)) in quarters.iter_mut().zip(used_counts).enumerate() {
        let mut updated = false;
        let initial = idx;
        while quarter.len() < quarter_size && used_count + quarter.len() < list_size {
            if can_add(i, idx) {
                quarter.push(idx);
                updated = true;
            } else {
                skips.push(idx);
            }
            idx += 1;
            if idx == list_size {
                idx = 0;
            }
            if idx == initial {
                if !updated {
                    return None;
                }
                updated = false;
            }
        }
    }
    Some(QuarterWalk {
        quarters,
        skip_list: skips.finish(),
    })
}

/// The quarters of a mode 0 (no skips) or mode 1 row: one wrapping cursor fills every quarter
/// (duplicates possible, 28f) and passes over the decoded indices, whose own cursor never rewinds
/// (28i). `list_size` is not zero.
// Core: v24.1 llmq/utils.cpp:686 ReplayLegacyQuarters
pub fn replay_legacy_quarters(
    list_size: usize,
    quorum_count: usize,
    quarter_size: usize,
    skip_list: &[i32],
) -> QuarterPositions {
    let mut quarters = empty_quarters(quorum_count);
    let mut skip = decode_skip_list(skip_list).into_iter().peekable();
    // Core's `int idx`, compared with the decoded `int`s; the list is a masternode list's
    // entries, so its length fits.
    let len = i32::try_from(list_size).unwrap_or(i32::MAX);
    let mut idx = 0i32;
    for quarter in &mut quarters {
        while quarter.len() < quarter_size {
            if skip.peek() == Some(&idx) {
                skip.next();
            } else {
                quarter.push(idx as usize);
            }
            idx += 1;
            if idx == len {
                idx = 0;
            }
        }
    }
    quarters
}

/// v24.1's walk: it goes on over the list from quorum to quorum and gives a quarter up once every
/// candidate in a row was skipped, keeping what it has. The skip list holds the steps, counted
/// across all quorums, at which a candidate was skipped: the first absolute, each later one as a
/// positive difference. `None` if a difference does not fit Core's `int`.
// Core: v24.1 llmq/utils.cpp:719 WalkNewQuarters
pub fn walk_new_quarters(
    list_size: usize,
    quorum_count: usize,
    quarter_size: usize,
    mut can_add: impl FnMut(usize, usize) -> bool,
) -> Option<QuarterWalk> {
    let mut quarters = empty_quarters(quorum_count);
    let mut skip_list = Vec::new();
    let mut step = 0usize;
    let mut previous_skip = 0usize;
    for (i, quarter) in quarters.iter_mut().enumerate() {
        let mut consecutive_skips = 0;
        while quarter.len() < quarter_size && consecutive_skips < list_size {
            let position = step % list_size;
            if can_add(i, position) {
                quarter.push(position);
                consecutive_skips = 0;
            } else {
                skip_list.push(i32::try_from(step - previous_skip).ok()?);
                previous_skip = step;
                consecutive_skips += 1;
            }
            step += 1;
        }
    }
    Some(QuarterWalk {
        quarters,
        skip_list,
    })
}

/// Inverts [`walk_new_quarters`]. `None` for a list that walk cannot have written: an entry out of
/// range, one the walk never reaches, or a position repeated within a quarter.
// Core: v24.1 llmq/utils.cpp:746 ReplayNewQuarters
pub fn replay_new_quarters(
    list_size: usize,
    quorum_count: usize,
    quarter_size: usize,
    skip_list: &[i32],
) -> Option<QuarterPositions> {
    let mut skip_steps = Vec::with_capacity(skip_list.len());
    let mut last = None;
    for &entry in skip_list {
        let delta = usize::try_from(entry).ok()?;
        let skip = match last {
            None => delta,
            Some(_) if delta == 0 => return None,
            Some(last) => delta.checked_add(last)?,
        };
        skip_steps.push(skip);
        last = Some(skip);
    }

    let mut quarters = empty_quarters(quorum_count);
    let mut skips = skip_steps.into_iter().peekable();
    let mut step = 0usize;
    for quarter in &mut quarters {
        let mut consecutive_skips = 0;
        let mut in_quarter = vec![false; list_size];
        while quarter.len() < quarter_size && consecutive_skips < list_size {
            if skips.next_if_eq(&step).is_some() {
                consecutive_skips += 1;
            } else {
                let position = step % list_size;
                if std::mem::replace(&mut in_quarter[position], true) {
                    return None;
                }
                quarter.push(position);
                consecutive_skips = 0;
            }
            step += 1;
        }
    }
    skips.peek().is_none().then_some(quarters)
}

/// The skip list [`walk_legacy_quarters`] stores for a [`walk_new_quarters`] walk that filled
/// every quarter.
// Core: v24.1 llmq/utils.cpp:782 LegacySkipListForWalk
pub fn legacy_skip_list_for_walk(list_size: usize, walk: &QuarterWalk) -> Vec<i32> {
    let mut encoder = SkipListEncoder::default();
    let mut step = 0usize;
    for &delta in &walk.skip_list {
        step += delta as usize;
        encoder.push(step % list_size);
    }
    encoder.finish()
}

/// `llmqLegacyRotationCycles`: the bases of the testnet cycles whose quarters could not all be
/// filled when they were mined, as Core prints them.
// Core: v24.1 kernel/chainparams.cpp:538
const TESTNET_LEGACY_CYCLES: [&str; 12] = [
    // 838368
    "000000c2b743330194753dd04612d315c6d6fa82bb2dd8133390d322665652a8",
    // 901152
    "0000019b49d8472cf7a61eebcde5b3ae76899fda0eb6977b4c4b89e83a61c5d6",
    // 901440
    "0000002ebb49b371fc4048530d4a86120ad7df05494f4f6796486794e074cbb0",
    // 901728
    "0000006bf3f118e89b51caabdf52ffbf25307fa3de29dbaaf4fd8885767b4a9b",
    // 902016
    "000000c62c4ec85e413a688ab555063cdb20f286b93f2ea30baa57a3ead62c32",
    // 902304
    "00000032576582b5908013c96bbccbeecb29266aaa65db56ef2a7a3f52d2e7f1",
    // 902592
    "0000008725d64d01965d95ae510dfcc74f00cfec09ac152e0b2e0eb2899b4e41",
    // 902880
    "00000130a955271036c1661e1892549d22b0089c03619446066cda443dd44dc8",
    // 903168
    "00000273417c2fdb13dcf3c35fcab3ace02605c67bd7b6c37df4f75038c357fc",
    // 1366560
    "0000007dba91b5abb6003250d435f1e84e28999fa46486f67fb47e5a91eebca3",
    // 1366848
    "000000bbf499d2303e41488c13296197a01647d7e1712e64390c8bbbf7e70906",
    // 1367136
    "0000017466c3129af87638058f3abc27096061a8b06d0894095ad7b640f46c79",
];

/// Core's `llmqLegacyRotationCycles` on `network`: block hashes as Core prints them.
pub fn legacy_rotation_cycles(network: Network) -> &'static [&'static str] {
    match network {
        Network::Testnet3 => &TESTNET_LEGACY_CYCLES,
        _ => &[],
    }
}

/// Core `IsLegacyRotationCycle`: whether the cycle based at `cycle_base` keeps the walk before
/// v24.1.
// Core: v24.1 llmq/utils.cpp:945 IsLegacyRotationCycle
pub fn is_legacy_rotation_cycle(network: Network, cycle_base: &BlockHash) -> bool {
    let cycles = legacy_rotation_cycles(network);
    !cycles.is_empty() && cycles.contains(&cycle_base.to_string().as_str())
}

/// Core `GetQuorumQuarterMembersBySnapshot`: the quarters of the cycle at `cycle_base` rebuilt
/// from its snapshot row (LQ1 §3.6.2).
///
/// The combined list is the cycle's sorted work list split by `active_quorum_members`: the unused
/// non-banned entries, then the used ones. Modes 0 and 1 are [`replay_legacy_quarters`], mode 4 is
/// [`replay_new_quarters`], and modes 2, 3 and unknown values give empty quarters (28g). A bitset
/// shorter than the work list, or a mode 4 list that does not replay, is
/// [`MemberError::BadSnapshot`].
///
/// `from_height` is the base height of the cycle being computed, Core's `nHeight`, which only
/// the combined list's line (to `trace`) prints; the line precedes the empty-list return.
// Core: v24.1 llmq/utils.cpp:215 GetQuorumQuarterMembersBySnapshot
#[allow(clippy::too_many_arguments)]
pub fn quarters_by_snapshot<E, L: MnListView>(
    ctx: &LlmqCtx<'_, E>,
    src: &dyn LlmqSource<L, Error = E>,
    llmq_type: LlmqType,
    params: &LlmqParams,
    cycle_base: BlockId,
    snapshot: &QuorumSnapshot,
    from_height: u32,
    trace: &dyn MemberTrace<L::Entry>,
) -> Result<CycleQuarters<L::Entry>, LlmqError<E>> {
    if !params.use_rotation {
        return Ok(Vec::new());
    }
    let cycle_height = ctx.height(cycle_base)?;
    if !cycle_height.is_multiple_of(dkg_interval(params)) {
        return Ok(Vec::new());
    }

    let work = work_block(ctx, cycle_base)?;
    let list = src.mn_list(work).map_err(MemberError::View)?.ok_or(MemberError::Missing(work))?;
    let modifier = hash_modifier(ctx, src, llmq_type, params, cycle_base)?;
    let bad_snapshot = |why| -> Result<LlmqError<E>, LlmqError<E>> {
        Ok(MemberError::BadSnapshot {
            llmq_type: llmq_type.to_base(),
            cycle_base: ctx.hash(cycle_base)?,
            why,
        })
    };
    let sorted = sorted_list(&*list, &modifier);
    if snapshot.active_quorum_members.len() < sorted.len() {
        return Err(bad_snapshot("bitmap too short")?);
    }
    let mut combined = Vec::new();
    let mut used = Vec::new();
    for (e, &is_used) in sorted.into_iter().zip(&snapshot.active_quorum_members) {
        if is_used {
            used.push(e);
        } else if !e.is_banned() {
            combined.push(e);
        }
    }
    combined.append(&mut used);
    if trace.takes_lines() {
        trace.event(MemberEvent::QuartersBySnapshot {
            cycle_height,
            from_height,
            combined: &combined,
        });
    }

    let quarter_size = quarter_size(params);
    let n = quorum_count(params);
    let len = combined.len();
    let positions = match snapshot.skip_mode() {
        Some(SnapshotSkipMode::NoSkipping) if len > 0 => {
            replay_legacy_quarters(len, n, quarter_size, &[])
        }
        Some(SnapshotSkipMode::SkippingEntries) if len > 0 => {
            replay_legacy_quarters(len, n, quarter_size, &snapshot.skip_list)
        }
        Some(SnapshotSkipMode::ShortQuarters) => {
            match replay_new_quarters(len, n, quarter_size, &snapshot.skip_list) {
                Some(positions) => positions,
                None => return Err(bad_snapshot("malformed skip list")?),
            }
        }
        _ => empty_quarters(n),
    };
    Ok(quarters_at(&combined, &positions))
}

/// The entries of `combined` at `positions`.
fn quarters_at<X: Clone>(combined: &[X], positions: &QuarterPositions) -> CycleQuarters<X> {
    positions.iter().map(|quarter| quarter.iter().map(|&p| combined[p].clone()).collect()).collect()
}

/// What the snapshot row of a cycle's new quarters is built from.
pub struct SnapshotInputs<S> {
    /// `MnsUsedAtH`.
    pub used: S,
    /// The encoded skip list.
    pub skip_list: Vec<i32>,
    /// Whether the row is stored in `MODE_SHORT_QUARTERS`.
    pub short_quarters: bool,
}

/// What [`new_quarters`] produced: the new quarters and, unless the walk before v24.1 returned
/// early (28e), the inputs of the snapshot row.
pub struct NewQuarters<L: MnListView> {
    /// The new quarter of each quorum index.
    pub quarters: CycleQuarters<L::Entry>,
    /// `None` on either early return (28e-1, 28e-2), where Core stores no row.
    pub snapshot_inputs: Option<SnapshotInputs<L::Scratch>>,
}

/// Core's `skipRemovedMNs` for the cycle based at `cycle_base_height` (28d): from V19 on, and on
/// testnet always. V19 is buried: Core tests the cycle base's height, which also serves a
/// predicted cycle.
// Core: v24.1 llmq/utils.cpp:390 BuildNewQuorumQuarterMembers
pub(crate) fn skip_removed_mns(chain: &ChainSetup, cycle_base_height: u32) -> bool {
    u64::from(cycle_base_height) + 1
        >= u64::from(chain.consensus.deployment_height(BuriedDeployment::V19).to_u32())
        || chain.network == Network::Testnet3
}

/// Core `BuildNewQuorumQuarterMembers` without the store (LQ1 §3.6.3): the new quarters of a
/// cycle whose work list is `all` and whose previous quarters are `previous` (H−C, H−2C, H−3C;
/// a cycle the rotation did not reach holds empty quarters).
///
/// `skip_removed` is Core's `skipRemovedMNs`: the previous quarters' masternodes no longer in
/// `all` stay in the used sets before V19 on every network but testnet (28d).
///
/// `step_walk` is false for a cycle of [`is_legacy_rotation_cycle`]. The step walk keeps short
/// quarters. Before V19 its candidates can include previous members the work list no longer has,
/// which a row cannot name: a cycle that has a short quarter, or fewer enabled masternodes than a
/// quarter, is then walked again without them.
///
/// The combined list's line goes to `trace` with `cycle_base_height` once the list is built: not
/// on the too-few-enabled return, and before the "not enough masternodes" return.
///
/// `None` only where the step walk's skip list overflows Core's `int`, for which Core gives no
/// quorums and stores no row.
// Core: v24.1 llmq/utils.cpp:362 BuildNewQuorumQuarterMembers
#[allow(clippy::too_many_arguments)]
pub fn new_quarters<L: MnListView>(
    params: &LlmqParams,
    all: &L,
    previous: &[CycleQuarters<L::Entry>; PREVIOUS_CYCLES],
    modifier: &QuorumModifier,
    skip_removed: bool,
    step_walk: bool,
    cycle_base_height: u32,
    trace: &dyn MemberTrace<L::Entry>,
) -> Option<NewQuarters<L>> {
    let n = quorum_count(params);
    let quarter_size = quarter_size(params);
    let no_row = || NewQuarters {
        quarters: empty_quarters(n),
        snapshot_inputs: None,
    };
    let too_few_enabled = all.counts().enabled < quarter_size;
    if !step_walk && too_few_enabled {
        return Some(no_row());
    }

    let members_at = |idx: usize| {
        previous.iter().flat_map(move |cycle| cycle.get(idx).into_iter().flatten()).filter(|mn| {
            let pro_tx_hash = mn.pro_tx_hash();
            !(skip_removed && !all.contains(pro_tx_hash)) && !all.is_pose_banned(pro_tx_hash)
        })
    };
    // Core swallows `AddMN`'s exceptions (28b).
    let used_at_index = |idx| {
        let mut used = all.new_scratch();
        members_at(idx).for_each(|mn| _ = used.try_add(mn));
        used
    };
    let mut used = all.new_scratch();
    (0..n).flat_map(members_at).for_each(|mn| _ = used.try_add(mn));

    let mut not_used = Vec::new();
    all.for_each(false, &mut |e| {
        if !used.contains(e.pro_tx_hash()) && !e.is_banned() {
            not_used.push(e.clone());
        }
    });
    let mut combined = calculate_quorum(not_used, modifier, 0, false);
    combined.extend(sorted_scratch(&used, modifier));
    if trace.takes_lines() {
        trace.event(MemberEvent::NewQuarters {
            cycle_base_height,
            combined: &combined,
        });
    }

    if !step_walk {
        let mut used_by_index: Vec<L::Scratch> = (0..n).map(used_at_index).collect();
        let used_counts: Vec<usize> = used_by_index.iter().map(ScratchMnList::total).collect();
        let walk = walk_legacy_quarters(combined.len(), quarter_size, &used_counts, |i, pos| {
            joins(&mut used_by_index[i], &combined[pos])
        });
        return Some(walk.map_or_else(no_row, |walk| NewQuarters {
            quarters: quarters_at(&combined, &walk.quarters),
            snapshot_inputs: Some(SnapshotInputs {
                used,
                skip_list: walk.skip_list,
                short_quarters: false,
            }),
        }));
    }

    let step_walk = |combined: &[L::Entry]| {
        let mut used_by_index: Vec<L::Scratch> = (0..n).map(used_at_index).collect();
        walk_new_quarters(combined.len(), n, quarter_size, |i, pos| {
            joins(&mut used_by_index[i], &combined[pos])
        })
    };
    let mut walk = step_walk(&combined);
    let mut short_quarters =
        walk.as_ref().is_some_and(|w| w.quarters.iter().any(|q| q.len() < quarter_size));
    if (short_quarters || too_few_enabled)
        && combined.iter().any(|mn| !all.contains(mn.pro_tx_hash()))
    {
        combined.retain(|mn| all.contains(mn.pro_tx_hash()));
        walk = step_walk(&combined);
        short_quarters = true;
    }
    let walk = walk?;
    Some(NewQuarters {
        quarters: quarters_at(&combined, &walk.quarters),
        snapshot_inputs: Some(SnapshotInputs {
            used,
            skip_list: if short_quarters {
                walk.skip_list
            } else {
                legacy_skip_list_for_walk(combined.len(), &walk)
            },
            short_quarters,
        }),
    })
}

/// Core's `can_add`: records `candidate` in a quorum's used set unless it is there or `AddMN`
/// refuses it.
fn joins<S: ScratchMnList>(used: &mut S, candidate: &S::Entry) -> bool {
    !used.contains(candidate.pro_tx_hash()) && used.try_add(candidate).is_ok()
}

/// Core `BuildQuorumSnapshot` (LQ1 §3.6.4): one bit per masternode of `all` (`GetCounts().total`),
/// set at the sorted positions of the used ones; mode 4 for short quarters, else mode 0 with an
/// empty skip list and mode 1 with any other.
// Core: v24.1 llmq/utils.cpp:329 BuildQuorumSnapshot, :498 BuildNewQuorumQuarterMembers
pub fn build_quorum_snapshot<L: MnListView>(
    all: &L,
    inputs: SnapshotInputs<L::Scratch>,
    modifier: &QuorumModifier,
) -> QuorumSnapshot {
    let mut active_quorum_members = vec![false; all.counts().total];
    for (bit, e) in active_quorum_members.iter_mut().zip(sorted_list(all, modifier)) {
        *bit = inputs.used.contains(e.pro_tx_hash());
    }
    QuorumSnapshot {
        active_quorum_members,
        skip_list_mode: if inputs.short_quarters {
            4
        } else {
            i32::from(!inputs.skip_list.is_empty())
        },
        skip_list: inputs.skip_list,
    }
}

/// One rotated cycle as Core's `ComputeQuorumMembersByQuarterRotation` builds it.
struct Cycle<X> {
    /// Quorum `i` = H−3C[i] ‖ H−2C[i] ‖ H−C[i] ‖ new[i].
    quorums: Vec<QuorumMembers<X>>,
    /// The row Core stores, if it stores one.
    snapshot: Option<QuorumSnapshot>,
}

/// Core `ComputeQuorumMembersByQuarterRotation(params, work, cycleBaseHeight, modifier,
/// predicting)` (LQ1 §3.6.5), with the row it stores returned rather than stored.
///
/// `cycle_base` is the cycle's base where it is known: always unless `predicting`.
///
/// `None` is Core's `{}`: parameters that do not rotate at this height, a skip list that
/// overflows, or, `predicting`, a previous cycle below genesis, without a row or with one that
/// does not replay. Otherwise the loop over previous cycles stops
/// at the first such cycle (28a, 28e), computed with no view call for a negative height (EV
/// addendum §2.5); a cycle the view does not hold is an error.
///
/// Core's lines go to `trace` in Core's order (LQ2 D28): the work list's count, each previous
/// cycle's combined list, the new quarters' combined list, the snapshot's count when a row is
/// stored, every index's quarters, then every index's quorum.
// Core: v24.1 llmq/utils.cpp:848 ComputeRotationQuarters
#[allow(clippy::too_many_arguments)]
fn quarter_rotation<E, L: MnListView>(
    ctx: &LlmqCtx<'_, E>,
    src: &dyn LlmqSource<L, Error = E>,
    rows: &dyn SnapshotRows<Error = E>,
    llmq_type: LlmqType,
    params: &LlmqParams,
    work: BlockId,
    cycle_base_height: u32,
    cycle_base: Option<BlockId>,
    modifier: &QuorumModifier,
    predicting: bool,
    trace: &dyn MemberTrace<L::Entry>,
) -> Result<Option<Cycle<L::Entry>>, LlmqError<E>> {
    let interval = dkg_interval(params);
    if !params.use_rotation || !cycle_base_height.is_multiple_of(interval) {
        return Ok(None);
    }
    let step_walk = match cycle_base {
        Some(base) => !is_legacy_rotation_cycle(ctx.params().network, &ctx.hash(base)?),
        None => true,
    };
    let n = quorum_count(params);
    let all = src.mn_list(work).map_err(MemberError::View)?.ok_or(MemberError::Missing(work))?;
    if trace.takes_lines() {
        trace.event(MemberEvent::Rotation {
            llmq_type,
            cycle_base_height,
            enabled: all.counts().enabled,
        });
    }

    let mut previous: [CycleQuarters<L::Entry>; PREVIOUS_CYCLES] =
        std::array::from_fn(|_| empty_quarters(n));
    let work_height = ctx.height(work)?;
    for (k, quarters) in (1..).zip(previous.iter_mut()) {
        // `GetAncestor` is null below genesis and above the work block.
        let height = i64::from(cycle_base_height) - i64::from(interval) * k;
        let found = match u32::try_from(height) {
            Ok(h) if h <= work_height => {
                let cycle = ctx.ancestor_below(work, h)?;
                rows.get(llmq_type, &ctx.hash(cycle)?)
                    .map_err(MemberError::View)?
                    .map(|snapshot| (cycle, snapshot))
            }
            _ => None,
        };
        let Some((cycle, snapshot)) = found else {
            if predicting {
                return Ok(None);
            }
            break;
        };
        *quarters = match quarters_by_snapshot(
            ctx,
            src,
            llmq_type,
            params,
            cycle,
            &snapshot,
            cycle_base_height,
            trace,
        ) {
            Err(MemberError::BadSnapshot {
                ..
            }) if predicting => return Ok(None),
            quarters => quarters?,
        };
    }

    let skip_removed = skip_removed_mns(ctx.params(), cycle_base_height);
    let Some(mut new) = new_quarters(
        params,
        &*all,
        &previous,
        modifier,
        skip_removed,
        step_walk,
        cycle_base_height,
        trace,
    ) else {
        return Ok(None);
    };
    let snapshot = match new.snapshot_inputs {
        Some(inputs) if !predicting => {
            if trace.takes_lines() {
                trace.event(MemberEvent::Snapshot {
                    cycle_base_height,
                    total: all.counts().total,
                });
            }
            Some(build_quorum_snapshot(&*all, inputs, modifier))
        }
        _ => None,
    };

    if trace.takes_lines() {
        for i in 0..n {
            trace.event(MemberEvent::QuarterComposition {
                cycle_base_height,
                index: i,
                previous: previous
                    .each_ref()
                    .map(|cycle| cycle.get(i).map_or(&[][..], Vec::as_slice)),
                new: &new.quarters[i],
            });
        }
    }

    let quorums = (0..n)
        .map(|i| {
            let mut quorum = Vec::new();
            for cycle in previous.iter_mut().rev() {
                if let Some(quarter) = cycle.get_mut(i) {
                    quorum.append(quarter);
                }
            }
            quorum.append(&mut new.quarters[i]);
            if trace.takes_lines() {
                trace.event(MemberEvent::QuorumComposition {
                    cycle_base_height,
                    index: i,
                    members: &quorum,
                });
            }
            Arc::from(quorum)
        })
        .collect();
    Ok(Some(Cycle {
        quorums,
        snapshot,
    }))
}

/// Every quorum of the rotated cycle at `cycle_base`, by quorum index, as Core's rotated
/// `GetAllQuorumMembers` computes them on a cache miss (LQ1 §3.6.6): the work block
/// `cycle_base − 8`, the cycle base's modifier, the rotation, and the snapshot row stored
/// through `rows`, keyed by the cycle base, when Core stores one. The store is the call's last
/// step, as in Core, where nothing after it reads a row or fails.
///
/// The caller has routed `cycle_base` as a rotated cycle base
/// ([`members_route`](super::members_route)), as Core's `GetAllQuorumMembers` has: like Core's,
/// this reads the work block and the modifier first and checks neither DIP0024's activation nor
/// the route, so a type that does not rotate, or a block that is not a cycle base, gives no
/// quorums (Core's `{}`) only after those reads. Callers reach it through a members facade or
/// [`super::members::members_uncached`].
// Core: v24.0.0 llmq/utils.cpp:700-714 GetAllQuorumMembers (rotated miss)
pub fn compute_by_quarter_rotation<E, L: MnListView>(
    ctx: &LlmqCtx<'_, E>,
    src: &dyn LlmqSource<L, Error = E>,
    rows: &mut dyn SnapshotRows<Error = E>,
    llmq_type: LlmqType,
    cycle_base: BlockId,
) -> Result<Vec<QuorumMembers<L::Entry>>, LlmqError<E>> {
    compute_by_quarter_rotation_traced(ctx, src, rows, llmq_type, cycle_base, &NoMemberTrace)
}

/// [`compute_by_quarter_rotation`] with the rotation's `-debug=llmq` lines sent to `trace`
/// (LQ2 D28): the node's `GetAllQuorumMembers` passes its log, every other caller none.
// Core: v24.0.0 llmq/utils.cpp:700-714 GetAllQuorumMembers (rotated miss)
pub fn compute_by_quarter_rotation_traced<E, L: MnListView>(
    ctx: &LlmqCtx<'_, E>,
    src: &dyn LlmqSource<L, Error = E>,
    rows: &mut dyn SnapshotRows<Error = E>,
    llmq_type: LlmqType,
    cycle_base: BlockId,
    trace: &dyn MemberTrace<L::Entry>,
) -> Result<Vec<QuorumMembers<L::Entry>>, LlmqError<E>> {
    let params = ctx.llmq(llmq_type)?;
    let cycle_base_height = ctx.height(cycle_base)?;
    let work = work_block(ctx, cycle_base)?;
    let modifier = hash_modifier(ctx, src, llmq_type, params, cycle_base)?;
    let Some(cycle) = quarter_rotation(
        ctx,
        src,
        &*rows,
        llmq_type,
        params,
        work,
        cycle_base_height,
        Some(cycle_base),
        &modifier,
        false,
        trace,
    )?
    else {
        return Ok(Vec::new());
    };
    if let Some(snapshot) = &cycle.snapshot {
        rows.store(llmq_type, &ctx.hash(cycle_base)?, snapshot).map_err(MemberError::View)?;
    }
    Ok(cycle.quorums)
}

/// Core v24 `ComputeQuorumMembersFromWorkBlock(type, work, quorumHeight)` (LQ1 §3.6.8; `quorum
/// dkginfo`): the members of the quorum at `quorum_height` predicted from its work block, which
/// may precede the quorum's own blocks. Reads rows, never stores one, and is uncached in Core too.
///
/// `None` where Core returns `nullopt`: an unconfigured type, an index out of range, a `work` that
/// is not `cycle base − 8`, V20 not active after `work`, or a rotated cycle missing a previous
/// cycle or its row. `tip` is the block Core takes the cycle base from, if the cycle has begun.
// Core: v24.1 llmq/utils.cpp:951 ComputeQuorumMembersFromWorkBlock
pub fn compute_quorum_members_from_work_block<E, L: MnListView>(
    ctx: &LlmqCtx<'_, E>,
    src: &dyn LlmqSource<L, Error = E>,
    rows: &dyn SnapshotRows<Error = E>,
    llmq_type: LlmqType,
    tip: BlockId,
    work: BlockId,
    quorum_height: i32,
) -> Result<Option<QuorumMembers<L::Entry>>, LlmqError<E>> {
    let Some(params) = ctx.params().consensus.llmq(llmq_type) else {
        return Ok(None);
    };
    // Core's `int` arithmetic; `dkgInterval` is positive (`LlmqCtx::new`).
    let quorum_index = quorum_height % i32::from(params.dkg_interval);
    let cycle_base_height = quorum_height - quorum_index;
    let index_limit = if params.use_rotation {
        i32::from(params.signing_active_quorum_count)
    } else {
        1
    };
    if quorum_index < 0
        || quorum_index >= index_limit
        || i64::from(ctx.height(work)?) != i64::from(cycle_base_height) - i64::from(WORK_DIFF_DEPTH)
    {
        return Ok(None);
    }
    if !ctx.deployments().active_after(Some(work), Deployment::Buried(BuriedDeployment::V20)) {
        return Ok(None);
    }
    let modifier = hash_modifier_from_work_block(ctx, src, llmq_type, work)?;

    if !params.use_rotation {
        let consensus = &ctx.params().consensus;
        let evo_only = llmq_type == consensus.llmq_type_platform
            && i64::from(quorum_height) + 1
                >= i64::from(consensus.deployment_height(BuriedDeployment::V19).to_u32());
        let list =
            src.mn_list(work).map_err(MemberError::View)?.ok_or(MemberError::Missing(work))?;
        let mut candidates = Vec::with_capacity(list.counts().total);
        list.for_each(true, &mut |e| candidates.push(e.clone()));
        let size = usize::from(params.size);
        return Ok(Some(calculate_quorum(candidates, &modifier, size, evo_only).into()));
    }

    // The checks above make `cycle_base_height` at least 8 and `quorum_index` a valid index.
    let (cycle_base_height, index) =
        (cycle_base_height.unsigned_abs(), quorum_index.unsigned_abs() as usize);
    let cycle_base = if cycle_base_height <= ctx.height(tip)? {
        Some(ctx.ancestor_below(tip, cycle_base_height)?)
    } else {
        None
    };
    let cycle = quarter_rotation(
        ctx,
        src,
        rows,
        llmq_type,
        params,
        work,
        cycle_base_height,
        cycle_base,
        &modifier,
        true,
        &NoMemberTrace,
    )?;
    Ok(cycle.and_then(|c| c.quorums.get(index).cloned()))
}
