use std::collections::{BTreeMap, BTreeSet};

use dash_consensus::TxRef;
use dash_consensus::primitives::TxHash;
use dashd_wallet_api::{
    Amount, CoinControl, Created, FeeLimits, FeeReason, KeyUse, Recipient, SpendOps,
};

use crate::ledger::Sent;
use crate::ops::Ops;
use crate::state::MAX_TX_FEE;
use crate::{Result, later};

// Core: wallet/wallet.h:97
const WALLET_MIN_FEE: Amount = 1000;

impl SpendOps for Ops<'_> {
    fn create_transaction(
        &mut self,
        _recipients: &[Recipient],
        _control: &CoinControl,
        _sign: Option<KeyUse>,
    ) -> Result<Created> {
        later("spending", "WL2b")
    }

    fn fund_transaction(
        &mut self,
        _template: TxRef,
        _change_pos: Option<u32>,
        _subtract_fee: &BTreeSet<u32>,
        _control: &CoinControl,
        _lock_unspents: bool,
    ) -> Result<Created> {
        later("spending", "WL2b")
    }

    fn commit_transaction(
        &mut self,
        tx: TxRef,
        values: BTreeMap<String, String>,
        order_form: Vec<(String, String)>,
    ) -> Result<TxHash> {
        let sent = Sent {
            values,
            order_form,
        };
        self.state.commit(&tx, sent)
    }

    /// `GetRequiredFeeRate`, which the minimum is never below.
    // Core: wallet/fees.cpp:22
    fn minimum_fee_rate(&self, _control: &CoinControl) -> (Amount, FeeReason) {
        (WALLET_MIN_FEE.max(self.wallet.chain.relay_min_fee()), FeeReason::Required)
    }

    fn max_signed_size(&self, _tx: &TxRef) -> Option<u32> {
        None
    }

    // Core: wallet/wallet.h:91-118
    fn fee_limits(&self) -> FeeLimits {
        FeeLimits {
            wallet_min_fee: WALLET_MIN_FEE,
            max_tx_fee: MAX_TX_FEE,
            fallback_allowed: true,
            discard_rate: 10_000,
        }
    }
}
