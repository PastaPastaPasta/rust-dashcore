//! Core's `coin_age_relayfee_tests` (`v24.1.0rc3 src/test/coin_age_relayfee_tests.cpp`).

use std::collections::BTreeMap;

use dash_primitives::{Transaction, TxHash, TxIn};

use super::*;

const COIN: Amount = 100_000_000;
const MIN_RELAY: Amount = 100_000;
const COIN_AGE: Amount = 1_000;
const BLOCKS_PER_DAY: i32 = 576;

fn p2pkh() -> Vec<u8> {
    [&[0x76, 0xa9, 0x14][..], &[0; 20], &[0x88, 0xac]].concat()
}

fn size(inputs: usize, outputs: usize) -> u32 {
    (10 + 148 * inputs + 34 * outputs) as u32
}

fn outputs(values: &[Amount]) -> Vec<TxOut> {
    values.iter().map(|&value| TxOut::from_duffs(value, p2pkh().into())).collect()
}

fn fee(inputs: usize, values: &[Amount], credit: Amount) -> Amount {
    get_min_relay_fee(MIN_RELAY, COIN_AGE, size(inputs, values.len()), &outputs(values), credit)
}

/// Coins by outpoint, and the inputs that spend them.
#[derive(Default)]
struct Coins {
    coins: BTreeMap<OutPoint, Coin>,
    inputs: Vec<OutPoint>,
}

impl Coins {
    fn missing(&mut self) -> OutPoint {
        let outpoint = OutPoint::new(TxHash::from([self.inputs.len() as u8 + 1; 32]), 0);
        self.inputs.push(outpoint);
        outpoint
    }

    fn add(&mut self, value: Amount, height: u32) -> OutPoint {
        let outpoint = self.missing();
        self.coins.insert(outpoint, Coin::new(value, &[], height, false));
        outpoint
    }

    fn credit(&self, tip_height: i32) -> Amount {
        let tx = tx(TxType::Spend, &self.inputs, &[]);
        coin_age_credit_of_inputs(&tx, |outpoint| self.coins.get(outpoint), tip_height)
    }
}

fn tx(tx_type: TxType, inputs: &[OutPoint], outputs: &[(Amount, &[u8])]) -> Tx {
    let version = if tx_type == TxType::Spend {
        2
    } else {
        3
    };
    Tx::new(Transaction::new(
        version,
        tx_type,
        inputs.iter().map(|&prevout| TxIn::new(prevout, vec![].into(), u32::MAX)).collect(),
        outputs.iter().map(|&(v, script)| TxOut::from_duffs(v, script.to_vec().into())).collect(),
        0,
        vec![],
    ))
}

#[test]
fn coin_earns_credit_for_its_value_and_age() {
    for (value, confirmations, credit) in [
        (COIN, BLOCKS_PER_DAY, 22_500),
        (COIN, 1, 39),
        (COIN / 100, 100 * BLOCKS_PER_DAY, 22_500),
        // The 546 duff outputs of a flood earn an eighth of a duff per day.
        (546, BLOCKS_PER_DAY, 0),
        (546, 365 * BLOCKS_PER_DAY, 44),
        (COIN, 0, 0),
        (COIN, -1, 0),
        (0, BLOCKS_PER_DAY, 0),
        (-COIN, BLOCKS_PER_DAY, 0),
        (MAX_MONEY, 1, MAX_MONEY / COIN_AGE_CREDIT_BLOCKS),
        (MAX_MONEY, i32::MAX, MAX_MONEY),
        (i64::MAX, i32::MAX, MAX_MONEY),
    ] {
        assert_eq!(get_coin_age_credit(value, confirmations), credit, "{value} {confirmations}");
    }
}

#[test]
fn credit_counts_confirmed_inputs_only() {
    let tip = 1_000;
    let mut coins = Coins::default();
    coins.add(COIN, (tip - BLOCKS_PER_DAY + 1) as u32);
    assert_eq!(coins.credit(tip), 22_500);
    // A coin in the tip block has one confirmation.
    coins.add(10 * COIN, tip as u32);
    assert_eq!(coins.credit(tip), 22_500 + 390);
    // Neither a coin still in the mempool nor one the view doesn't have adds anything.
    coins.add(1_000 * COIN, crate::accept::view::MEMPOOL_HEIGHT);
    coins.missing();
    assert_eq!(coins.credit(tip), 22_500 + 390);
    assert_eq!((coins.credit(-1), coins.credit(-2)), (0, 0));
    coins.add(MAX_MONEY, 1);
    coins.add(MAX_MONEY, 1);
    assert_eq!(coins.credit(i32::MAX - 1), MAX_MONEY);
}

#[test]
fn payment_fee_falls_with_coin_age() {
    let payment = [COIN / 20, COIN / 20];
    let (full, lowest) = (22_600, 226);
    for (credit, want) in [
        (0, full),
        (-1, full),
        (1, full - 1),
        (10_000, full - 10_000),
        (full - lowest - 1, lowest + 1),
        (full - lowest, lowest),
        (MAX_MONEY, lowest),
    ] {
        assert_eq!(fee(1, &payment, credit), want, "{credit}");
    }
    for (value, days, want) in [
        (COIN, 0, full),
        (COIN, 1, lowest),
        (COIN / 10, 1, 20_350),
        (COIN / 10, 7, 6_850),
        (COIN / 10, 10, lowest),
        (COIN / 100, 7, 21_025),
        (COIN / 100, 100, lowest),
    ] {
        let credit = get_coin_age_credit(value, days * BLOCKS_PER_DAY);
        assert_eq!(fee(1, &payment, credit), want, "{value} {days}");
    }
}

#[test]
fn small_outputs_keep_the_full_rate() {
    let full = COIN_AGE_FULL_OUTPUT_VALUE;
    // The 34 bytes of an output pay 99 duffs/byte more the closer its value is to zero.
    for (values, want) in [
        ([full, full], 226),
        ([full, full - 1], 226 + 99),
        ([full, full / 2], 226 + 17 * 99),
        ([full, 546], 226 + 34 * 99),
        ([full, 0], 226 + 34 * 99),
        ([0, 0], 226 + 68 * 99),
    ] {
        assert_eq!(fee(1, &values, MAX_MONEY), want, "{values:?}");
    }

    // A flood transaction: 1 input, 2850 outputs of 546 duffs.
    let flood = vec![546; 2_850];
    let flood_size = size(1, flood.len());
    let flood_fee = get_fee(MIN_RELAY, flood_size);
    assert_eq!(fee(1, &flood, 0), flood_fee);
    assert_eq!(fee(1, &flood, MAX_MONEY), flood_fee - 99 * i64::from(flood_size - 96_371));

    // Sweeping 600 of them, aged a year, into one output.
    let credit = 600 * get_coin_age_credit(546, 365 * BLOCKS_PER_DAY);
    let want = get_fee(MIN_RELAY, size(600, 1)) - 600 * 44;
    assert_eq!(fee(600, &[600 * 546 - 88_844], credit), want);
}

#[test]
fn fee_stays_between_both_rates() {
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    let mut below = |n: i64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n as u64) as i64
    };
    for _ in 0..1_000 {
        let values: Vec<Amount> =
            (0..below(20)).map(|_| below(3 * COIN_AGE_FULL_OUTPUT_VALUE)).collect();
        let inputs = 1 + below(10) as usize;
        let size = size(inputs, values.len());
        let (full, lowest) = (get_fee(MIN_RELAY, size), get_fee(COIN_AGE, size));
        let credit = below(2 * full);
        let got = fee(inputs, &values, credit);
        assert!(lowest <= got && got <= full, "{values:?} {credit}");
        assert!(got >= full - credit, "{values:?} {credit}");
        assert!(got >= fee(inputs, &values, credit + 1), "{values:?} {credit}");
    }
}

#[test]
fn no_discount_without_a_lower_rate() {
    let vout = outputs(&[COIN, COIN]);
    let fee = |min, aged| get_min_relay_fee(min, aged, 226, &vout, MAX_MONEY);
    assert_eq!(fee(MIN_RELAY, MIN_RELAY), 22_600);
    assert_eq!(fee(COIN_AGE, MIN_RELAY), 226);
    assert_eq!(fee(0, 0), 0);
    assert_eq!(fee(MIN_RELAY, 0), 0);
}

#[test]
fn coinjoin_collateral_shape() {
    let (fee, max) = (COINJOIN_COLLATERAL_FEE, MAX_COINJOIN_COLLATERAL_VALUE);
    let (p2pkh, burn) = (p2pkh(), vec![0x6a]);
    let p2sh = [&[0xa9, 0x14][..], &[0; 20], &[0x87]].concat();
    let is_collateral = |tx_type, values: &[Amount], outs: &[(Amount, &[u8])]| {
        let mut coins = Coins::default();
        values.iter().for_each(|&value| _ = coins.add(value, 1));
        is_coinjoin_collateral(&tx(tx_type, &coins.inputs, outs), |o| coins.coins.get(o))
    };
    let spend =
        |values: &[Amount], outs: &[(Amount, &[u8])]| is_collateral(TxType::Spend, values, outs);
    assert!(spend(&[max], &[(max - fee, &p2pkh)]));
    assert!(spend(&[2 * fee], &[(fee, &p2pkh)]));
    assert!(spend(&[fee], &[(0, &burn)]));
    assert!(spend(&[max], &[(0, &burn)]));

    assert!(!spend(&[max], &[(max - fee + 1, &p2pkh)]));
    assert!(!spend(&[max + 1], &[(max + 1 - fee, &p2pkh)]));
    assert!(!spend(&[fee - 1], &[(0, &burn)]));
    assert!(!spend(&[max], &[(max - fee, &p2sh)]));
    assert!(!spend(&[max], &[(fee, &p2pkh), (fee, &p2pkh)]));
    assert!(!spend(&[fee, fee], &[(fee, &p2pkh)]));
    assert!(!spend(&[max], &[]));
    assert!(!spend(&[], &[(0, &burn)]));
    assert!(!is_collateral(TxType::AssetLock, &[max], &[(max - fee, &p2pkh)]));
    let mut coins = Coins::default();
    let missing = coins.missing();
    assert!(!is_coinjoin_collateral(&tx(TxType::Spend, &[missing], &[(0, &burn)]), |_| None));
}
