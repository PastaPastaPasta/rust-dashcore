use std::collections::BTreeMap;

use dash_consensus::TxRef;
use dash_consensus::primitives::{BlockHash, OutPoint, TxHash};

use super::wallet::*;
use crate::chain::{BlockKey, FeeReason, WalletChain};
use crate::error::WalletError;
use crate::events::ChangeType;
use crate::keys::*;
use crate::ops::*;
use crate::wallet::{Wallet as _, WalletKind};
use crate::{Amount, KeyId, Script};

/// The wallet under its lock. `state` is `with`'s copy.
pub(super) struct Ops<'a> {
    pub wallet: &'a FakeWallet,
    pub state: &'a mut State,
}

pub(super) fn not_modelled<T>(name: &str) -> Result<T> {
    Err(WalletError::Misc(format!("not modelled by the fake: {name}")))
}

pub(super) fn known_table(table: ExtTable) -> Result<&'static str> {
    let known = ExtTable::KNOWN.into_iter().find(|known| *known == table.0);
    known.ok_or_else(|| WalletError::Misc(format!("no wallet table {}", table.0)))
}

fn no_tx() -> WalletError {
    WalletError::InvalidAddressOrKey("Invalid or non-wallet transaction id".into())
}

impl Ops<'_> {
    /// One write: what `f` changed stays only when it returns Ok.
    fn write<T>(&mut self, f: impl FnOnce(&mut Ops<'_>) -> Result<T>) -> Result<T> {
        let mut next = self.state.clone();
        let out = f(&mut Ops {
            wallet: self.wallet,
            state: &mut next,
        })?;
        self.wallet.take_failure()?;
        *self.state = next;
        Ok(out)
    }

    fn has_flag(&self, flag: u64) -> bool {
        self.state.data.flags & flag != 0
    }

    fn fill_pools(&mut self, size: Option<u32>) {
        self.state.fill_pools(self.wallet.name(), size, self.wallet.chain.now());
    }

    fn take(&mut self, pool: Pool) -> Result<KeyId> {
        if !self.can_get_addresses(pool == Pool::Internal) {
            return Err(match self.wallet.kind() {
                WalletKind::Descriptor => {
                    WalletError::KeypoolRanOut("Error: No addresses available.".into())
                }
                WalletKind::Legacy => pool_ran_out(),
            });
        }
        self.fill_pools(None);
        let key = self.state.pools[pool as usize].pop_front().ok_or_else(pool_ran_out)?;
        self.state.notify(|wallet, l| l.can_get_addresses_changed(wallet));
        Ok(key)
    }

    fn put_label(&mut self, script: &[u8], label: &str, purpose: Option<AddressPurpose>) {
        let old = self.state.address_book.get(script);
        let change = match old {
            Some(entry) if !entry.is_change() => ChangeType::Updated,
            _ => ChangeType::New,
        };
        let entry = AddressBookEntry {
            script: script.to_vec(),
            label: Some(label.to_owned()),
            purpose: purpose.or(old.and_then(|entry| entry.purpose)),
        };
        self.state.address_book.insert(script.to_vec(), entry);
        let script = script.to_vec();
        self.state.notify(move |wallet, l| l.address_book_changed(wallet, &script, change));
    }

    fn tx_mut(&mut self, txid: &TxHash) -> Result<&mut WalletTx> {
        self.state.data.txs.get_mut(txid).map(|tx| &mut tx.tx).ok_or_else(no_tx)
    }

    fn fake_tx(&self, tx: &WalletTx) -> Option<&FakeTx> {
        self.state.data.txs.get(&tx.tx.txid())
    }

    fn script(&self, script: &[u8]) -> Option<&FakeScript> {
        self.state.data.scripts.get(script)
    }

    fn key_with(&self, id: &KeyId, use_: KeyUse) -> Result<Option<WalletKey>> {
        let Some(key) = self.state.keys.get(id) else {
            return Ok(None);
        };
        self.require(use_)?;
        Ok(Some(key.load()))
    }

    fn mnemonic(&self) -> Option<(SecretBytes, SecretBytes)> {
        let secret = |text: &str| SecretBytes::new(text.as_bytes().to_vec());
        let (mnemonic, passphrase) = self.state.data.mnemonic.as_ref()?;
        Some((secret(mnemonic), secret(passphrase)))
    }

    /// `wtxOrdered`.
    fn ordered(&self) -> Vec<&WalletTx> {
        let mut txs: Vec<&WalletTx> = self.state.data.txs.values().map(|tx| &tx.tx).collect();
        txs.sort_by_key(|tx| tx.order_pos);
        txs
    }

    fn next_created(&self, name: &str) -> Result<Created> {
        self.wallet.next_created().unwrap_or_else(|| not_modelled(name))
    }
}

impl InfoOps for Ops<'_> {
    fn info(&self) -> WalletInfo {
        let data = &self.state.data;
        let pool_size = |pool: Pool| self.state.pools[pool as usize].len() as u32;
        let pooled = self.state.pools.iter().flatten();
        let scripts = pooled.filter_map(|key| data.scripts.get(&p2pkh(key)));
        WalletInfo {
            name: self.wallet.name().to_owned(),
            version: data.version,
            format: "sqlite",
            balances: data.balances,
            tx_count: data.txs.len(),
            time_first_key: data.birth_time.filter(|_| self.wallet.kind() == WalletKind::Legacy),
            key_pool_oldest: scripts.filter_map(|script| script.timestamp).min(),
            key_pool_size: pool_size(Pool::External),
            key_pool_size_internal: pool_size(Pool::Internal),
            keys_left: data.keys_left_since_backup,
            unlocked_until: self.state.passphrase.is_some().then_some(self.state.relock_time),
            pay_tx_fee: data.pay_tx_fee,
            hd: data.hd.clone(),
            private_keys_enabled: !self.has_flag(flags::DISABLE_PRIVATE_KEYS),
            avoid_reuse: self.has_flag(flags::AVOID_REUSE),
            scanning: self.wallet.scanning(),
            descriptors: self.wallet.kind() == WalletKind::Descriptor,
            external_signer: self.has_flag(flags::EXTERNAL_SIGNER),
            last_processed_block: self.last_block(),
        }
    }

    fn flags(&self) -> u64 {
        self.state.data.flags
    }

    fn set_flag(&mut self, flag: u64, on: bool) -> Result<()> {
        self.write(|ops| {
            if on {
                ops.state.data.flags |= flag;
            } else {
                ops.state.data.flags &= !flag;
            }
            Ok(())
        })
    }

    fn last_block(&self) -> Option<BlockKey> {
        self.wallet.last_block()
    }

    fn best_block_locator(&self) -> Vec<BlockHash> {
        self.state.data.best_block.clone()
    }

    fn birth_time(&self) -> Option<i64> {
        self.state.data.birth_time
    }

    fn version(&self) -> i32 {
        self.state.data.version
    }

    fn upgrade(&mut self, _version: i32) -> Result<()> {
        not_modelled("upgrade")
    }

    fn set_pay_tx_fee(&mut self, rate_per_kb: Amount) -> Result<()> {
        self.write(|ops| {
            ops.state.data.pay_tx_fee = rate_per_kb;
            Ok(())
        })
    }

    fn chain(&self) -> &dyn WalletChain {
        &*self.wallet.chain
    }
}

impl KeyOps for Ops<'_> {
    fn lock_state(&self) -> LockState {
        self.state.lock
    }

    fn require(&self, use_: KeyUse) -> Result<()> {
        self.state.require(use_)
    }

    fn unlocked_until(&self) -> i64 {
        self.state.relock_time
    }

    fn solving_data(&self, script: &[u8]) -> Option<SolvingData> {
        self.script(script)?.solving.clone()
    }

    fn with_signing_data(
        &self,
        scripts: &[&[u8]],
        use_: KeyUse,
        f: &mut dyn FnMut(&SigningData),
    ) -> Result<()> {
        let mut public = SolvingData::default();
        for solving in scripts.iter().filter_map(|script| self.solving_data(script)) {
            public.redeem_scripts.extend(solving.redeem_scripts);
            public.pubkeys.extend(solving.pubkeys);
        }
        let mut keys = Vec::new();
        for (id, key) in &self.state.keys {
            if public.pubkeys.iter().any(|public| public.pubkey == key.public.pubkey) {
                keys.extend(self.key_with(id, use_)?);
            }
        }
        f(&SigningData::new(public, keys));
        Ok(())
    }

    fn with_key(&self, id: &KeyId, use_: KeyUse, f: &mut dyn FnMut(&WalletKey)) -> Result<bool> {
        let key = self.key_with(id, use_)?;
        key.iter().for_each(f);
        Ok(key.is_some())
    }

    fn pubkey(&self, id: &KeyId) -> Option<PubKeyInfo> {
        self.state.keys.get(id).map(|key| key.public.clone())
    }

    fn import_key(&mut self, _key: &WalletKey, _birth: Birth) -> Result<ImportOutcome> {
        not_modelled("import_key")
    }

    fn import_keys(
        &mut self,
        _keys: &mut dyn Iterator<Item = (WalletKey, Birth)>,
    ) -> Result<Vec<ImportOutcome>> {
        not_modelled("import_keys")
    }

    fn import_pubkey(&mut self, _pubkey: &[u8], _birth: Birth) -> Result<ImportOutcome> {
        not_modelled("import_pubkey")
    }

    fn import_script(
        &mut self,
        _script: &[u8],
        _p2sh: bool,
        _birth: Birth,
    ) -> Result<Vec<ImportOutcome>> {
        not_modelled("import_script")
    }

    fn add_redeem_script(&mut self, _script: &[u8]) -> Result<()> {
        not_modelled("add_redeem_script")
    }

    fn import_scripts(&mut self, _scripts: &[&[u8]], _timestamp: i64) -> Result<()> {
        not_modelled("import_scripts")
    }

    fn import_pubkeys(
        &mut self,
        _keys: &[PubKeyInfo],
        _add_keypool: bool,
        _internal: bool,
        _timestamp: i64,
    ) -> Result<()> {
        not_modelled("import_pubkeys")
    }

    fn import_script_pubkeys(
        &mut self,
        _label: Option<&str>,
        _scripts: &[&[u8]],
        _have_solving_data: bool,
        _timestamp: i64,
    ) -> Result<()> {
        not_modelled("import_script_pubkeys")
    }

    fn import_descriptor(&mut self, _descriptor: &DescriptorImport) -> Result<ImportOutcome> {
        not_modelled("import_descriptor")
    }

    /// The same strings either way.
    fn descriptors(
        &self,
        with_secrets: bool,
        f: &mut dyn FnMut(&DescriptorInfo, Option<Mnemonic<'_>>),
    ) -> Result<()> {
        if with_secrets {
            self.require(KeyUse::Export)?;
        }
        let mnemonic = self.mnemonic().filter(|_| with_secrets);
        let mnemonic = mnemonic.as_ref().map(|(mnemonic, passphrase)| (mnemonic, passphrase));
        self.state.data.descriptors.iter().for_each(|descriptor| f(descriptor, mnemonic));
        Ok(())
    }

    fn have_watch_only(&self) -> bool {
        self.state.data.scripts.values().any(|script| script.mine.contains(IsMine::WATCH_ONLY))
    }

    fn hd_info(&self) -> Option<HdInfo> {
        self.state.data.hd.clone()
    }

    fn set_hd_seed(&mut self, _seed: Option<&SecretBytes>, _new_keypool: bool) -> Result<()> {
        not_modelled("set_hd_seed")
    }

    fn upgrade_to_hd(
        &mut self,
        _mnemonic: Option<&SecretBytes>,
        _passphrase: Option<&SecretBytes>,
    ) -> Result<()> {
        not_modelled("upgrade_to_hd")
    }

    fn with_mnemonic(&self, f: &mut dyn FnMut(&SecretBytes, &SecretBytes)) -> Result<bool> {
        let Some((mnemonic, passphrase)) = self.mnemonic() else {
            return Ok(false);
        };
        self.require(KeyUse::Export)?;
        f(&mnemonic, &passphrase);
        Ok(true)
    }
}

impl AddressOps for Ops<'_> {
    fn new_destination(&mut self, label: &str, purpose: Option<AddressPurpose>) -> Result<Script> {
        self.write(|ops| {
            let script = p2pkh(&ops.take(Pool::External)?);
            ops.put_label(&script, label, purpose.or(Some(AddressPurpose::Receive)));
            Ok(script)
        })
    }

    fn new_change_destination(&mut self) -> Result<Script> {
        self.write(|ops| Ok(p2pkh(&ops.take(Pool::Internal)?)))
    }

    fn reserve_destination(&mut self, pool: Pool) -> Result<Reserved> {
        self.write(|ops| {
            let key = ops.take(pool)?;
            let token = ops.state.next_token;
            ops.state.next_token += 1;
            ops.state.reserved.insert(token, (pool, key));
            let pubkey = ops.state.keys[&key].public.pubkey.clone();
            Ok(Reserved::new(p2pkh(&key), pubkey, token))
        })
    }

    fn keep_destination(&mut self, reserved: Reserved) -> Result<()> {
        self.write(|ops| {
            let kept = ops.state.reserved.remove(&reserved.token());
            kept.map(drop).ok_or_else(|| WalletError::Misc("the key is not reserved".into()))
        })
    }

    fn return_destination(&mut self, reserved: Reserved) {
        if let Some((pool, key)) = self.state.reserved.remove(&reserved.token()) {
            self.state.pools[pool as usize].push_front(key);
            self.state.notify(|wallet, l| l.can_get_addresses_changed(wallet));
        }
    }

    fn top_up(&mut self, size: Option<u32>) -> Result<()> {
        self.write(|ops| {
            if ops.wallet.kind() == WalletKind::Legacy {
                ops.require(KeyUse::KeyPoolTopUp)?;
            }
            ops.fill_pools(size);
            Ok(())
        })
    }

    fn new_keypool(&mut self) -> Result<()> {
        self.write(|ops| {
            ops.require(KeyUse::KeyPoolTopUp)?;
            ops.state.pools = Default::default();
            ops.state.data.keys_left_since_backup = 0;
            ops.state.notify(|wallet, l| l.keypool_replaced(wallet));
            ops.fill_pools(None);
            Ok(())
        })
    }

    fn is_mine(&self, script: &[u8]) -> IsMine {
        self.script(script).map_or(IsMine::empty(), |script| script.mine)
    }

    fn address_info(&self, script: &[u8]) -> AddressInfo {
        let known = self.script(script);
        let is_mine = self.is_mine(script);
        let label = self.state.address_book.get(script).and_then(|entry| entry.label.clone());
        let solving = known.and_then(|known| known.solving.as_ref());
        AddressInfo {
            is_mine,
            solvable: solving.is_some(),
            parent_descriptor: known.and_then(|known| known.parent_descriptor.clone()),
            is_change: !is_mine.is_empty() && label.is_none(),
            timestamp: known.and_then(|known| known.timestamp),
            hd_chain_id: self.state.data.hd.as_ref().map(|hd| hd.chain_id),
            origin: solving
                .and_then(|solving| solving.pubkeys.first())
                .and_then(|key| key.origin.clone()),
            label,
        }
    }

    fn set_address_book(
        &mut self,
        script: &[u8],
        label: &str,
        purpose: Option<AddressPurpose>,
    ) -> Result<()> {
        self.write(|ops| {
            ops.put_label(script, label, purpose);
            Ok(())
        })
    }

    fn del_address_book(&mut self, script: &[u8]) -> Result<bool> {
        self.write(|ops| {
            if !ops.is_mine(script).is_empty() {
                return Ok(false);
            }
            ops.state.dest_data.retain(|(other, _), _| other != script);
            ops.state.address_book.remove(script);
            let script = script.to_vec();
            ops.state.notify(move |wallet, l| {
                l.address_book_changed(wallet, &script, ChangeType::Deleted);
            });
            Ok(true)
        })
    }

    fn address_book(&self, f: &mut dyn FnMut(&AddressBookEntry)) {
        self.state.address_book.values().for_each(f);
    }

    fn address_book_entry(&self, script: &[u8]) -> Option<AddressBookEntry> {
        self.state.address_book.get(script).cloned()
    }

    fn can_get_addresses(&self, internal: bool) -> bool {
        let pool = match internal {
            true => Pool::Internal,
            false => Pool::External,
        };
        self.state.makes_keys() || !self.state.pools[pool as usize].is_empty()
    }

    fn parent_descriptors(&self, script: &[u8]) -> Vec<String> {
        self.script(script).and_then(|known| known.parent_descriptor.clone()).into_iter().collect()
    }

    fn key_pool_size(&self) -> u32 {
        let info = self.info();
        info.key_pool_size + info.key_pool_size_internal
    }

    fn address_groupings(&self) -> Vec<Vec<Script>> {
        self.state.data.address_groupings.clone()
    }

    fn address_balances(&self) -> Vec<(Script, Amount)> {
        self.state.data.address_balances.clone()
    }

    fn dest_data(&self, script: &[u8], key: &str) -> Option<String> {
        self.state.dest_data.get(&(script.to_vec(), key.to_owned())).cloned()
    }

    fn set_dest_data(&mut self, script: &[u8], key: &str, value: Option<&str>) -> Result<()> {
        self.write(|ops| {
            let key = (script.to_vec(), key.to_owned());
            match value {
                Some(value) => ops.state.dest_data.insert(key, value.to_owned()),
                None => ops.state.dest_data.remove(&key),
            };
            Ok(())
        })
    }
}

impl LedgerOps for Ops<'_> {
    fn tx(&self, txid: &TxHash) -> Option<WalletTx> {
        self.state.data.txs.get(txid).map(|tx| tx.tx.clone())
    }

    fn txs_ordered(&self, f: &mut dyn FnMut(&WalletTx) -> bool) {
        let _ = self.ordered().into_iter().all(f);
    }

    fn txs_newest_first(&self, f: &mut dyn FnMut(&WalletTx) -> bool) {
        let _ = self.ordered().into_iter().rev().all(f);
    }

    fn tx_count(&self) -> usize {
        self.state.data.txs.len()
    }

    fn depth(&self, tx: &WalletTx) -> i32 {
        let tip = self.last_block().map_or(-1, |tip| tip.height);
        match tx.state {
            TxState::Confirmed {
                height,
                ..
            } => tip - height + 1,
            TxState::Conflicted {
                height,
                ..
            } => height - tip - 1,
            TxState::InMempool
            | TxState::Inactive {
                ..
            } => 0,
        }
    }

    fn blocks_to_maturity(&self, tx: &WalletTx) -> i32 {
        const COINBASE_MATURITY: i32 = 100;
        match tx.tx.is_coinbase() {
            true => (COINBASE_MATURITY + 1 - self.depth(tx)).max(0),
            false => 0,
        }
    }

    fn conflicts(&self, txid: &TxHash) -> Vec<TxHash> {
        self.state.data.txs.get(txid).map(|tx| tx.conflicts.clone()).unwrap_or_default()
    }

    fn amounts(&self, tx: &WalletTx, _filter: IsMine, _include_change: bool) -> TxAmounts {
        self.fake_tx(tx).map(|tx| tx.amounts.clone()).unwrap_or_default()
    }

    fn is_trusted(&self, tx: &WalletTx) -> bool {
        self.fake_tx(tx).is_some_and(|tx| tx.trusted)
    }

    fn credit(&self, tx: &WalletTx, _filter: IsMine) -> Amount {
        self.fake_tx(tx).map_or(0, |tx| tx.credit)
    }

    fn debit(&self, tx: &WalletTx, _filter: IsMine) -> Amount {
        self.fake_tx(tx).map_or(0, |tx| tx.debit)
    }

    fn is_from_me(&self, tx: &WalletTx, filter: IsMine) -> bool {
        self.debit(tx, filter) > 0
    }

    fn can_abandon(&self, txid: &TxHash) -> bool {
        self.tx(txid).is_some_and(|tx| {
            tx.state
                == TxState::Inactive {
                    abandoned: false,
                }
        })
    }

    fn abandon(&mut self, txid: &TxHash) -> Result<()> {
        self.write(|ops| {
            if !ops.can_abandon(txid) {
                return Err(WalletError::InvalidAddressOrKey(
                    "Transaction not eligible for abandonment".into(),
                ));
            }
            let state = TxState::Inactive {
                abandoned: true,
            };
            ops.tx_mut(txid)?.state = state;
            ops.state.tx_changed(*txid, ChangeType::Updated, state);
            Ok(())
        })
    }

    fn set_tx_value(&mut self, txid: &TxHash, key: &str, value: &str) -> Result<()> {
        self.write(|ops| {
            ops.tx_mut(txid)?.values.insert(key.to_owned(), value.to_owned());
            Ok(())
        })
    }

    fn import_pruned_funds(&mut self, _tx: TxRef, _block: BlockKey, _pos: u32) -> Result<()> {
        not_modelled("import_pruned_funds")
    }

    fn remove_txs(&mut self, txids: &[TxHash]) -> Result<Vec<TxHash>> {
        self.write(|ops| {
            let mut removed = Vec::new();
            for txid in txids {
                if let Some(tx) = ops.state.data.txs.remove(txid) {
                    ops.state.tx_changed(*txid, ChangeType::Deleted, tx.tx.state);
                    removed.push(*txid);
                }
            }
            Ok(removed)
        })
    }

    fn resubmit(&mut self, _relay: bool, _force: bool) -> Vec<TxHash> {
        let mut txs = Vec::new();
        self.txs_ordered(&mut |tx| {
            if self.can_abandon(&tx.tx.txid()) {
                txs.push(tx.tx.clone());
            }
            true
        });
        let txids = txs.iter().map(|tx| tx.txid()).collect();
        self.state.broadcasts.extend(txs);
        txids
    }
}

impl CoinOps for Ops<'_> {
    fn balances(&self, _min_depth: i32, _avoid_reuse: bool, _add_locked: bool) -> Balances {
        self.state.data.balances
    }

    fn available_coins(&self, filter: &CoinFilter) -> Vec<Coin> {
        let include_locked =
            filter.include_locked || filter.coin_type == CoinType::OnlyMasternodeCollateral;
        let max_count = match filter.max_count {
            0 => usize::MAX,
            count => usize::try_from(count).unwrap_or(usize::MAX),
        };
        let mut sum = 0;
        let coins = self.state.data.coins.iter().filter(|fake| {
            let coin = &fake.coin;
            !fake.spent
                && (filter.coin_type == CoinType::All || fake.types.contains(&filter.coin_type))
                && (filter.min_depth..=filter.max_depth).contains(&coin.depth)
                && (filter.min_amount..=filter.max_amount).contains(&coin.value)
                && (coin.safe || !filter.only_safe)
                && (coin.spendable
                    || (filter.include_watch_only && coin.solvable)
                    || !filter.only_spendable)
                && (include_locked || !self.is_locked_coin(&coin.outpoint))
                && !(filter.avoid_reuse && self.has_flag(flags::AVOID_REUSE) && coin.reused)
                && filter.scripts.as_ref().is_none_or(|scripts| scripts.contains(&coin.script))
        });
        let coins = coins.map(|fake| fake.coin.clone()).take(max_count);
        coins
            .take_while(|coin| {
                let more = sum < filter.min_sum;
                sum += coin.value;
                more
            })
            .collect()
    }

    fn txo(&self, outpoint: &OutPoint) -> Option<Coin> {
        let mut coins = self.state.data.coins.iter().map(|fake| &fake.coin);
        coins.find(|coin| coin.outpoint == *outpoint).cloned()
    }

    fn is_spent(&self, outpoint: &OutPoint) -> bool {
        self.state.data.coins.iter().any(|fake| fake.spent && fake.coin.outpoint == *outpoint)
    }

    /// Only the coins whose transaction is in [`FakeData::txs`].
    fn unspent_outpoints(&self, f: &mut dyn FnMut(&TxRef, u32)) {
        for fake in self.state.data.coins.iter().filter(|fake| !fake.spent) {
            let outpoint = fake.coin.outpoint;
            if let Some(tx) = self.state.data.txs.get(&outpoint.txid()) {
                f(&tx.tx.tx, outpoint.index());
            }
        }
    }

    fn lock_coin(&mut self, outpoint: &OutPoint, persist: bool) -> Result<bool> {
        self.write(|ops| {
            let new = ops.state.locked_coins.insert(*outpoint);
            if persist {
                ops.state.stored_coin_locks.insert(*outpoint);
            }
            if new {
                ops.state.notify(|wallet, l| l.locked_coins_changed(wallet));
            }
            Ok(new)
        })
    }

    fn unlock_coin(&mut self, outpoint: &OutPoint, persist: bool) -> Result<bool> {
        self.write(|ops| {
            let old = ops.state.locked_coins.remove(outpoint);
            if old && persist {
                ops.state.stored_coin_locks.remove(outpoint);
            }
            if old {
                ops.state.notify(|wallet, l| l.locked_coins_changed(wallet));
            }
            Ok(old)
        })
    }

    fn unlock_all_coins(&mut self) -> Result<()> {
        self.write(|ops| {
            let unlocked = std::mem::take(&mut ops.state.locked_coins);
            ops.state.stored_coin_locks.retain(|outpoint| !unlocked.contains(outpoint));
            if !unlocked.is_empty() {
                ops.state.notify(|wallet, l| l.locked_coins_changed(wallet));
            }
            Ok(())
        })
    }

    fn locked_coins(&self) -> Vec<OutPoint> {
        self.state.locked_coins.iter().copied().collect()
    }

    fn is_locked_coin(&self, outpoint: &OutPoint) -> bool {
        self.state.locked_coins.contains(outpoint)
    }
}

impl SpendOps for Ops<'_> {
    fn create_transaction(
        &mut self,
        _recipients: &[Recipient],
        _control: &CoinControl,
        _sign: bool,
    ) -> Result<Created> {
        self.next_created("create_transaction")
    }

    fn fund_transaction(
        &mut self,
        _template: TxRef,
        _control: &CoinControl,
        _lock_unspents: bool,
    ) -> Result<Created> {
        self.next_created("fund_transaction")
    }

    fn commit_transaction(
        &mut self,
        tx: TxRef,
        values: BTreeMap<String, String>,
        order_form: Vec<(String, String)>,
    ) -> Result<TxHash> {
        self.write(|ops| {
            let now = u32::try_from(ops.wallet.chain.now()).unwrap_or(u32::MAX);
            ops.state.put_tx(FakeTx::from(WalletTx {
                tx: tx.clone(),
                state: TxState::Inactive {
                    abandoned: false,
                },
                order_pos: ops.state.next_order_pos,
                time_received: now,
                time_smart: now,
                from_me: true,
                values,
                order_form,
            }));
            let txid = tx.txid();
            ops.state.broadcasts.push(tx);
            Ok(txid)
        })
    }

    fn minimum_fee_rate(&self, _control: &CoinControl) -> (Amount, FeeReason) {
        self.state.data.minimum_fee_rate
    }

    fn max_signed_size(&self, _tx: &TxRef) -> Option<u32> {
        self.state.data.max_signed_size
    }

    fn fee_limits(&self) -> FeeLimits {
        self.state.data.fee_limits
    }
}

impl CoinJoinOps for Ops<'_> {
    fn coinjoin_salt(&self) -> [u8; 32] {
        self.state.coinjoin_salt
    }

    fn set_coinjoin_salt(&mut self, salt: [u8; 32]) -> Result<()> {
        self.write(|ops| {
            ops.state.coinjoin_salt = salt;
            Ok(())
        })
    }

    fn coinjoin_rounds(&self, outpoint: &OutPoint) -> i32 {
        self.txo(outpoint).map_or(0, |coin| coin.coinjoin_rounds)
    }

    fn is_fully_mixed(&self, outpoint: &OutPoint) -> bool {
        self.state.data.fully_mixed.contains(outpoint)
    }

    fn anonymizable_balance(&self, _skip_denominated: bool, _skip_unconfirmed: bool) -> Amount {
        self.state.data.anonymizable_balance
    }

    fn keys_left_since_backup(&self) -> i64 {
        self.state.data.keys_left_since_backup
    }

    fn clear_keys_left(&mut self) -> Result<()> {
        self.write(|ops| {
            ops.state.data.keys_left_since_backup = 0;
            Ok(())
        })
    }

    fn auto_backup_state(&self) -> AutoBackup {
        match self.wallet.kind() {
            WalletKind::Descriptor => AutoBackup::NotNeeded,
            WalletKind::Legacy => AutoBackup::Off,
        }
    }
}

impl ExtStore for Ops<'_> {
    fn ext_get(&self, table: ExtTable, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let table = known_table(table)?;
        Ok(self.state.ext.get(table).and_then(|rows| rows.get(key)).cloned())
    }

    fn ext_put(&mut self, table: ExtTable, key: &[u8], value: &[u8]) -> Result<()> {
        self.write(|ops| {
            let table = known_table(table)?;
            ops.state.ext.entry(table).or_default().insert(key.to_vec(), value.to_vec());
            Ok(())
        })
    }

    fn ext_delete(&mut self, table: ExtTable, key: &[u8]) -> Result<bool> {
        self.write(|ops| {
            let table = known_table(table)?;
            Ok(ops.state.ext.entry(table).or_default().remove(key).is_some())
        })
    }

    fn ext_scan(
        &self,
        table: ExtTable,
        prefix: &[u8],
        f: &mut dyn FnMut(&[u8], &[u8]) -> bool,
    ) -> Result<()> {
        let rows = self.state.ext.get(known_table(table)?);
        let mut rows = rows.into_iter().flatten().filter(|(key, _)| key.starts_with(prefix));
        let _ = rows.all(|(key, value)| f(key, value));
        Ok(())
    }
}
