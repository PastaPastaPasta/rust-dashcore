//! `wallet/coinselection.cpp` and the choice of coins in `wallet/spend.cpp`.
//!
//! Core has four solvers, but `ChooseSelectionResult` empties the groups it hands to branch and
//! bound, to CoinGrinder and to the single random draw, because none of them knows mixed coins.
//! They then find nothing, so only the knapsack solver is here.

use std::collections::BTreeMap;

use dash_coinjoin::denom::{calculate_amount_priority, is_denominated_amount};
use dash_consensus::primitives::OutPoint;
use dash_p2p::rng::FastRandom;
use dashd_wallet_api::{Amount, Script};

#[cfg(test)]
mod tests;

/// `OUTPUT_GROUP_MAX_ENTRIES`.
// Core: wallet/spend.cpp:35
pub(super) const GROUP_MAX_ENTRIES: usize = 100;
/// `MAX_STANDARD_TX_SIZE`.
// Core: policy/policy.h:27
pub(super) const MAX_STANDARD_TX_SIZE: usize = 100_000;
// Core: wallet/coinselection.h:20-22
const CHANGE_LOWER: Amount = 50_000;
const CHANGE_UPPER: Amount = 1_000_000;

// Core: wallet/coinselection.cpp:21
const TOO_HEAVY: &str = "The inputs size exceeds the maximum weight. Please try sending a smaller amount or manually consolidating your wallet's UTXOs";

// Core: wallet/spend.cpp AutomaticCoinSelection
const LONG_CHAIN: &str = "Unconfirmed UTXOs are available, but spending them creates a chain of transactions that will be rejected by the mempool";

/// Why no coins were chosen: Core's text, or `None` for its empty error, "no selection found".
pub(super) type Unfunded = Option<&'static str>;

/// Core's `COutput` as the selection reads it, with what the chain says of its transaction.
#[derive(Clone, Debug)]
pub(super) struct Utxo {
    pub outpoint: OutPoint,
    pub value: Amount,
    pub script: Script,
    pub depth: i32,
    /// 0 for Core's -1.
    pub size: usize,
    pub from_me: bool,
    pub fee: Amount,
    pub long_term_fee: Amount,
    /// Whether Core's `OutputType` is `LEGACY`, else `UNKNOWN`.
    pub legacy: bool,
    pub ancestors: u64,
    pub descendants: u64,
    pub locked: bool,
}

impl Utxo {
    pub fn effective_value(&self) -> Amount {
        self.value - self.fee
    }
}

/// Core's `CoinSelectionParams`, for one transaction.
pub(super) struct Params {
    pub min_change_target: Amount,
    pub min_viable_change: Amount,
    pub change_fee: Amount,
    pub cost_of_change: Amount,
    /// `m_subtract_fee_outputs`.
    pub subtract_fee: bool,
    pub avoid_partial_spends: bool,
    /// The coin type is `ONLY_FULLY_MIXED`.
    pub fully_mixed: bool,
    pub max_input_size: usize,
    pub max_tx_fee: Amount,
}

/// How far from the tip a chain of unconfirmed coins may reach, and which coins may start one.
pub(super) struct Limits {
    pub max_ancestors: u64,
    pub max_descendants: u64,
    pub spend_zero_conf_change: bool,
    pub include_unsafe: bool,
    pub reject_long_chains: bool,
}

/// Core's `CoinEligibilityFilter`.
// Core: wallet/coinselection.h:201
#[derive(Clone, Copy, Debug)]
struct Filter {
    conf_mine: i32,
    conf_theirs: i32,
    max_ancestors: u64,
    max_descendants: u64,
    include_partial_groups: bool,
}

impl Filter {
    fn new(conf_mine: i32, conf_theirs: i32, max_ancestors: u64, max_descendants: u64) -> Filter {
        Filter {
            conf_mine,
            conf_theirs,
            max_ancestors,
            max_descendants,
            include_partial_groups: false,
        }
    }

    fn with_partial_groups(self) -> Filter {
        Filter {
            include_partial_groups: true,
            ..self
        }
    }
}

/// Core's `OutputGroup`: coins that are spent together, by their place among the utxos.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Group {
    coins: Vec<usize>,
    value: Amount,
    /// `GetSelectionAmount`.
    amount: Amount,
    size: usize,
    /// `fee - long_term_fee`.
    waste: Amount,
    from_me: bool,
    depth: i32,
    ancestors: u64,
    descendants: u64,
    /// Every coin has an InstantSend lock.
    locked: bool,
    /// The odd coins of an address that has whole groups too.
    partial: bool,
}

impl Group {
    // Core: wallet/coinselection.cpp OutputGroup::Insert, GetSelectionAmount
    fn new(coins: Vec<usize>, all: &[Utxo], subtract_fee: bool, partial: bool) -> Group {
        let members = || coins.iter().map(|&i| &all[i]);
        let value = members().map(|c| c.value).sum();
        Group {
            value,
            amount: if subtract_fee {
                value
            } else {
                members().map(Utxo::effective_value).sum()
            },
            size: members().map(|c| c.size).sum(),
            waste: members().map(|c| c.fee - c.long_term_fee).sum(),
            from_me: members().all(|c| c.from_me),
            depth: members().map(|c| c.depth).fold(999, i32::min),
            ancestors: members().map(|c| c.ancestors).sum(),
            descendants: members().map(|c| c.descendants).max().unwrap_or(0),
            locked: members().all(|c| c.locked),
            partial,
            coins,
        }
    }

    /// The order the knapsack solver tries groups in: larger ones first, then by less waste.
    // Core: wallet/coinselection.cpp `descending`
    fn rank(&self) -> (std::cmp::Reverse<Amount>, Amount) {
        (std::cmp::Reverse(self.amount), self.waste)
    }

    // Core: wallet/coinselection.cpp OutputGroup::EligibleForSpending
    fn eligible(&self, filter: &Filter) -> bool {
        let confirmations = if self.from_me {
            filter.conf_mine
        } else {
            filter.conf_theirs
        };
        (self.depth >= confirmations || self.locked)
            && self.ancestors <= filter.max_ancestors
            && self.descendants <= filter.max_descendants
            && (!self.partial || filter.include_partial_groups)
    }
}

/// `GroupOutputs`: every group of the coins `of`, whether a filter allows it or not.
// Core: wallet/spend.cpp GroupOutputs
fn groups(all: &[Utxo], of: &[usize], params: &Params) -> Vec<Group> {
    let group = |coins, partial| Group::new(coins, all, params.subtract_fee, partial);
    if !params.avoid_partial_spends {
        return of.iter().map(|&i| group(vec![i], false)).collect();
    }
    // Core's map orders its `CScript` keys by length first.
    let mut by_script: BTreeMap<(usize, &[u8]), Vec<usize>> = BTreeMap::new();
    for &i in of {
        let script = all[i].script.as_slice();
        by_script.entry((script.len(), script)).or_default().push(i);
    }
    let mut groups = Vec::new();
    for coins in by_script.values() {
        let chunks = coins.chunks(GROUP_MAX_ENTRIES);
        let several = chunks.len() > 1;
        // The last group comes first. Next to others it counts as partial, even when it is full.
        let chunks = chunks.rev().enumerate();
        groups.extend(chunks.map(|(nth, chunk)| group(chunk.to_vec(), nth == 0 && several)));
    }
    groups
}

/// What a selection spends: Core's `SelectionResult`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Selected {
    pub coins: Vec<usize>,
    pub value: Amount,
    /// The sum of `GetSelectionAmount`.
    pub amount: Amount,
    pub size: usize,
}

impl Selected {
    fn new<'a>(groups: impl IntoIterator<Item = &'a Group>) -> Selected {
        let mut selected = Selected::default();
        for group in groups {
            selected.coins.extend(&group.coins);
            selected.value += group.value;
            selected.amount += group.amount;
            selected.size += group.size;
        }
        selected
    }
}

/// `SelectionResult::GetChange` for coins that bring `amount`: 0 where Core forgoes the change.
// Core: wallet/coinselection.cpp:666-685
pub(super) fn change(amount: Amount, target: Amount, params: &Params) -> Amount {
    let change = if params.subtract_fee {
        amount - target
    } else {
        amount - target - params.change_fee
    };
    if change < params.min_viable_change {
        0
    } else {
        change
    }
}

/// `ComputeAndSetWaste`.
// Core: wallet/coinselection.cpp:523-548, :561-570
fn waste(selected: &Selected, all: &[Utxo], target: Amount, params: &Params) -> Amount {
    let spending: Amount = selected.coins.iter().map(|&i| all[i].fee - all[i].long_term_fee).sum();
    if change(selected.amount, target, params) > 0 && params.cost_of_change != 0 {
        spending + params.cost_of_change
    } else {
        spending + selected.amount - target
    }
}

/// `GenerateChangeTarget`.
// Core: wallet/coinselection.cpp:550-559
pub(super) fn change_target(payment: Amount, change_fee: Amount, rng: &mut FastRandom) -> Amount {
    if payment <= CHANGE_LOWER / 2 {
        return change_fee + CHANGE_LOWER;
    }
    let upper = payment.saturating_mul(2).min(CHANGE_UPPER);
    change_fee + rng.randrange((upper - CHANGE_LOWER) as u64) as Amount + CHANGE_LOWER
}

/// `ApproximateBestSubset`: the groups whose sum is closest to `target` from above, and the sum.
// Core: wallet/coinselection.cpp:274-325
fn best_subset(
    rng: &mut FastRandom,
    groups: &[Group],
    total: Amount,
    target: Amount,
) -> (Vec<bool>, Amount) {
    const ITERATIONS: usize = 1000;
    let mut best = (vec![true; groups.len()], total);
    // Core starts the count at 0, so a sum equal to the total never replaces "all of them".
    let mut best_count = 0;
    for _ in 0..ITERATIONS {
        if best.1 == target {
            break;
        }
        let mut included = vec![false; groups.len()];
        let (mut sum, mut count) = (0, 0);
        let mut reached = false;
        for pass in 0..2 {
            if reached {
                break;
            }
            for (i, group) in groups.iter().enumerate() {
                let take = if pass == 0 {
                    rng.randbool()
                } else {
                    !included[i]
                };
                if !take {
                    continue;
                }
                sum += group.amount;
                count += 1;
                included[i] = true;
                if sum >= target {
                    reached = true;
                    if sum < best.1 || (sum == best.1 && count < best_count) {
                        best = (included.clone(), sum);
                        best_count = count;
                    }
                    sum -= group.amount;
                    count -= 1;
                    included[i] = false;
                }
            }
        }
    }
    best
}

/// `KnapsackSolver`.
// Core: wallet/coinselection.cpp:349-472
fn knapsack(
    mut groups: Vec<Group>,
    target: Amount,
    params: &Params,
    rng: &mut FastRandom,
) -> Result<Selected, Unfunded> {
    if groups.is_empty() {
        return Err(None);
    }
    rng.shuffle(&mut groups);
    let mut change_target = params.min_change_target;
    // Spending denominations is the last resort, unless only they may be spent.
    let passes: &[bool] = if params.fully_mixed {
        groups.sort_by_key(|g| calculate_amount_priority(g.value));
        change_target = 0;
        &[true]
    } else {
        groups.sort_by_key(|g| is_denominated_amount(g.value));
        &[false, true]
    };
    // Without change the excess is paid as a fee, so it is known here.
    let within_fee = |selected: Selected| {
        if params.fully_mixed && selected.value - target > params.max_tx_fee {
            Err(None)
        } else {
            Ok(selected)
        }
    };

    let mut lowest_larger: Option<&Group> = None;
    let mut applicable = Vec::new();
    let mut total = 0;
    for &denominated in passes {
        applicable.clear();
        total = 0;
        for group in &groups {
            if !denominated && is_denominated_amount(group.value) {
                continue;
            }
            if group.amount == target {
                return Ok(Selected::new([group]));
            }
            if group.amount < target + change_target {
                applicable.push(group.clone());
                total += group.amount;
            } else if lowest_larger.is_none_or(|lowest| group.amount < lowest.amount) {
                lowest_larger = Some(group);
            }
        }
        if total == target {
            let selected = Selected::new(&applicable);
            if selected.size <= params.max_input_size {
                return Ok(selected);
            }
        }
        if total >= target {
            break;
        }
        match lowest_larger {
            Some(group) => return within_fee(Selected::new([group])),
            None if denominated => return Err(None),
            None => {}
        }
    }

    applicable.sort_by_key(Group::rank);
    let (mut best, mut sum) = best_subset(rng, &applicable, total, target);
    if sum != target && change_target != 0 && total >= target + change_target {
        (best, sum) = best_subset(rng, &applicable, total, target + change_target);
    }
    // The bigger coin, when the subset leaves too little change or is no smaller.
    if let Some(larger) = lowest_larger
        && ((sum != target && sum < target + change_target) || larger.amount <= sum)
    {
        return within_fee(Selected::new([larger]));
    }
    let chosen = applicable.iter().zip(best).filter_map(|(group, take)| take.then_some(group));
    let selected = Selected::new(chosen);
    if selected.size <= params.max_input_size {
        return within_fee(selected);
    }
    lowest_larger.map_or(Err(Some(TOO_HEAVY)), |larger| within_fee(Selected::new([larger])))
}

/// `AttemptSelection`: the least waste over the output types, each on its own; when none is
/// enough and `mix_types`, all coins together.
// Core: wallet/spend.cpp AttemptSelection, ChooseSelectionResult
fn attempt(
    all: &[Utxo],
    by_type: &[Vec<Group>],
    target: Amount,
    filter: &Filter,
    mix_types: bool,
    params: &Params,
    rng: &mut FastRandom,
) -> Result<Selected, Unfunded> {
    let by_type: Vec<Vec<Group>> = by_type
        .iter()
        .map(|groups| groups.iter().filter(|group| group.eligible(filter)).cloned().collect())
        .filter(|groups: &Vec<Group>| !groups.is_empty())
        .collect();
    let mut choose = |groups| knapsack(groups, target, params, rng);
    // One type's groups are not needed again.
    let mixed = if mix_types && by_type.len() > 1 {
        by_type.concat()
    } else {
        Vec::new()
    };
    let mut best: Option<(Amount, Selected)> = None;
    for groups in by_type {
        match choose(groups) {
            Ok(selected) => {
                let waste = waste(&selected, all, target, params);
                let better = best.as_ref().is_none_or(|(least, other)| {
                    waste < *least || (waste == *least && selected.coins.len() > other.coins.len())
                });
                if better {
                    best = Some((waste, selected));
                }
            }
            Err(None) => {}
            Err(error) => return Err(error),
        }
    }
    match best {
        Some((_, selected)) => Ok(selected),
        None => choose(mixed),
    }
}

/// `AutomaticCoinSelection`: coins for `target`, from ever less settled ones.
// Core: wallet/spend.cpp AutomaticCoinSelection
pub(super) fn select(
    all: &[Utxo],
    target: Amount,
    limits: &Limits,
    params: &Params,
    rng: &mut FastRandom,
) -> Result<Selected, Unfunded> {
    let of_type =
        |legacy| -> Vec<usize> { (0..all.len()).filter(|&i| all[i].legacy == legacy).collect() };
    let mut by_type: Vec<_> =
        [true, false].map(of_type).into_iter().filter(|coins| !coins.is_empty()).collect();
    if params.avoid_partial_spends && all.len() > GROUP_MAX_ENTRIES {
        for coins in &mut by_type {
            rng.shuffle(coins);
        }
    }

    let (ancestors, descendants) = (limits.max_ancestors.max(1), limits.max_descendants.max(1));
    let mut filters = vec![(Filter::new(1, 6, 0, 0), false), (Filter::new(1, 1, 0, 0), true)];
    if limits.spend_zero_conf_change {
        let most = |theirs| {
            (Filter::new(0, theirs, ancestors - 1, descendants - 1).with_partial_groups(), true)
        };
        filters.push((Filter::new(0, 1, 2, 2), true));
        filters.push((Filter::new(0, 1, (ancestors / 3).min(4), (descendants / 3).min(4)), true));
        filters.push((Filter::new(0, 1, ancestors / 2, descendants / 2), true));
        filters.push(most(1));
        if limits.include_unsafe {
            filters.push(most(0));
        }
        if !limits.reject_long_chains {
            filters.push((Filter::new(0, 1, u64::MAX, u64::MAX).with_partial_groups(), true));
        }
    }
    let by_type: Vec<_> = by_type.iter().map(|coins| groups(all, coins, params)).collect();
    // Core takes what the discarded groups count for in the selection, mostly their value after
    // fees, from the coins' whole value.
    let mut usable: Amount = all.iter().map(|coin| coin.value).sum();
    let mut long_chain = 0;
    for group in by_type.iter().flatten() {
        if filters.iter().any(|(filter, _)| group.eligible(filter)) {
            continue;
        }
        usable -= group.amount;
        if group.ancestors >= ancestors || group.descendants >= descendants {
            long_chain += group.amount;
        }
    }
    if usable < target {
        return Err((usable + long_chain > target).then_some(LONG_CHAIN));
    }

    let mut first_error = None;
    for (filter, mix_types) in &filters {
        match attempt(all, &by_type, target, filter, *mix_types, params, rng) {
            Ok(selected) => return Ok(selected),
            Err(error) => first_error = first_error.or(error),
        }
    }
    Err(first_error)
}
