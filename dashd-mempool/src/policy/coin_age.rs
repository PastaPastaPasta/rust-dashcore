//! The minimum relay fee discounted by coin age, in duffs and duffs per kB.

use dash_consensus::coins::{Coin, is_unspendable};
use dash_consensus::primitives::compact_size_len;
use dash_consensus::{Amount, MAX_MONEY, Tx};
use dash_primitives::{OutPoint, TxOut, TxType};

use super::consts::{
    COIN_AGE_CREDIT_BLOCKS, COIN_AGE_FULL_OUTPUT_VALUE, COINJOIN_COLLATERAL_FEE,
    MAX_COINJOIN_COLLATERAL_VALUE,
};
use super::dust::get_fee;
use super::solver::{TxoutType, solver};

/// The fee credit a spent coin has earned: `value * confirmations / COIN_AGE_CREDIT_BLOCKS`, at
/// most [`MAX_MONEY`]. The product can exceed 64 bits, so the whole and fractional parts are
/// divided separately.
// Core: v24.1.0rc3 src/policy/policy.cpp:52-60 GetCoinAgeCredit
pub fn get_coin_age_credit(value: Amount, confirmations: i32) -> Amount {
    if value <= 0 || confirmations <= 0 {
        return 0;
    }
    let value = value.min(MAX_MONEY);
    let confirmations = i64::from(confirmations);
    let credit = value / COIN_AGE_CREDIT_BLOCKS * confirmations
        + value % COIN_AGE_CREDIT_BLOCKS * confirmations / COIN_AGE_CREDIT_BLOCKS;
    credit.min(MAX_MONEY)
}

/// The sum of [`get_coin_age_credit`] over the coins `tx` spends. A coin that is missing or
/// still in the mempool (above `tip_height`) earns nothing, nor does any at a negative tip.
// Core: v24.1.0rc3 src/policy/policy.cpp:62-73 GetCoinAgeCredit
pub fn coin_age_credit_of_inputs<'a>(
    tx: &Tx,
    coin: impl Fn(&OutPoint) -> Option<&'a Coin>,
    tip_height: i32,
) -> Amount {
    let Ok(tip) = u32::try_from(tip_height) else {
        return 0;
    };
    tx.inputs()
        .iter()
        .filter_map(|input| coin(&input.prevout()))
        .filter(|coin| coin.height() <= tip)
        .fold(0, |credit: Amount, coin| {
            let confirmations = tip_height - coin.height() as i32 + 1;
            (credit + get_coin_age_credit(coin.value(), confirmations)).min(MAX_MONEY)
        })
}

/// The lowest fee `tx_size` bytes are relayed for: the fee at `min_relay_feerate` less
/// `coin_age_credit`, but not less than the fee at `coin_age_feerate`. The bytes of outputs worth
/// less than [`COIN_AGE_FULL_OUTPUT_VALUE`] are discounted only in proportion to their value.
// Core: v24.1.0rc3 src/policy/policy.cpp:75-93 GetMinRelayFee
pub fn get_min_relay_fee(
    min_relay_feerate: Amount,
    coin_age_feerate: Amount,
    tx_size: u32,
    outputs: &[TxOut],
    coin_age_credit: Amount,
) -> Amount {
    let full_fee = get_fee(min_relay_feerate, tx_size);
    let lowest_fee = get_fee(coin_age_feerate, tx_size);
    if lowest_fee >= full_fee {
        return full_fee;
    }
    let weighted: i64 = outputs
        .iter()
        .filter(|out| out.value() < COIN_AGE_FULL_OUTPUT_VALUE)
        .map(|out| {
            let script = out.script_pubkey().as_bytes().len();
            let size = 8 + compact_size_len(script as u64) + script;
            size as i64 * (COIN_AGE_FULL_OUTPUT_VALUE - out.value().max(0))
        })
        .sum();
    let small_output_bytes = ((weighted + COIN_AGE_FULL_OUTPUT_VALUE - 1)
        / COIN_AGE_FULL_OUTPUT_VALUE)
        .min(i64::from(tx_size));
    let kept = get_fee(min_relay_feerate - coin_age_feerate, small_output_bytes as u32);
    let max_discount = (full_fee - lowest_fee - kept).max(0);
    full_fee - coin_age_credit.clamp(0, max_discount)
}

/// Whether `tx` has the shape of a CoinJoin collateral: one input of at most
/// [`MAX_COINJOIN_COLLATERAL_VALUE`], one P2PKH or unspendable output, and a fee of
/// [`COINJOIN_COLLATERAL_FEE`] or more.
// Core: v24.1.0rc3 src/policy/policy.cpp:95-102 IsCoinJoinCollateral
pub fn is_coinjoin_collateral<'a>(tx: &Tx, coin: impl Fn(&OutPoint) -> Option<&'a Coin>) -> bool {
    let ([input], [output]) = (tx.inputs(), tx.outputs()) else {
        return false;
    };
    let script = output.script_pubkey().as_bytes();
    if tx.tx_type() != TxType::Spend
        || !(solver(script).0 == TxoutType::PubkeyHash || is_unspendable(script))
    {
        return false;
    }
    coin(&input.prevout()).is_some_and(|coin| {
        coin.value() <= MAX_COINJOIN_COLLATERAL_VALUE
            && coin.value() - output.value() >= COINJOIN_COLLATERAL_FEE
    })
}

#[cfg(test)]
#[path = "coin_age_tests.rs"]
mod tests;
