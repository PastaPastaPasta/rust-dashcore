use dash_signing::key_io::{Destination, extract_destination, hash160};
use dashd_wallet_api::{
    AddressBookEntry, AddressInfo, AddressOps, AddressPurpose, Amount, ChangeType, IsMine,
    KeyOps as _, Pool, Reserved, Script, WalletError,
};

use crate::Result;
use crate::ops::Ops;
use crate::spk::legacy::LegacyKeys;
use crate::state::Place;

/// A number of keys: each has an index below 2^31 or a row.
pub(super) fn count(keys: usize) -> u32 {
    u32::try_from(keys).unwrap_or(u32::MAX)
}

impl Ops<'_> {
    // Core: wallet/rpc/addresses.cpp:477-535, wallet/receive.cpp:52
    fn legacy_address_info(&self, legacy: &LegacyKeys, script: &[u8]) -> AddressInfo {
        let is_mine = legacy.is_mine(script);
        let known = legacy.can_provide(script);
        let details = legacy.details(script).filter(|_| known);
        let hd = details.as_ref().is_some_and(|details| details.hd);
        let label = self.address_book_entry(script).and_then(|entry| entry.label);
        AddressInfo {
            is_mine,
            solvable: known && legacy.is_solvable(script),
            parent_descriptor: None,
            is_change: !is_mine.is_empty() && label.is_none(),
            timestamp: details.as_ref().map(|details| details.created),
            hd_chain_id: legacy.chain().filter(|_| hd).map(|chain| chain.info.chain_id),
            origin: details.and_then(|details| details.origin),
            label,
        }
    }
}

impl AddressOps for Ops<'_> {
    fn new_destination(&mut self, label: &str, purpose: Option<AddressPurpose>) -> Result<Script> {
        self.state.write(|state| {
            let (place, script) = state.hand_out(Pool::External)?;
            state.keep(place)?;
            state.set_label(&script, label, purpose.or(Some(AddressPurpose::Receive)))?;
            Ok(script)
        })
    }

    fn new_change_destination(&mut self) -> Result<Script> {
        self.state.write(|state| {
            let (place, script) = state.hand_out(Pool::Internal)?;
            state.keep(place)?;
            Ok(script)
        })
    }

    fn reserve_destination(&mut self, pool: Pool) -> Result<Reserved> {
        let (place, script) = self.state.hand_out(pool)?;
        let pubkey = match (place, self.state.legacy()) {
            // An imported key can be in the pool while the wallet does not watch its address.
            (Place::Legacy(index), Some(legacy)) => {
                let key = legacy.pool_key(index).and_then(|key| legacy.pubkey(&key.id));
                key.map(<[u8]>::to_vec)
            }
            _ => self.solving_data(&script).and_then(|mut data| Some(data.pubkeys.pop()?.pubkey)),
        };
        let pubkey = pubkey.expect("the scripts of a pool have one key");
        Ok(Reserved::new(script, pubkey, self.state.reserve(place)))
    }

    fn keep_destination(&mut self, reserved: Reserved) -> Result<()> {
        match self.state.take_reserved(reserved.token(), &reserved.script) {
            Some(place) => self.state.keep(place),
            None => Err(WalletError::Misc("the key is not reserved".into())),
        }
    }

    fn return_destination(&mut self, reserved: Reserved) {
        if let Some(place) = self.state.take_reserved(reserved.token(), &reserved.script) {
            // An error has failed the wallet, and the commit gives it.
            let _ = self.state.give_back(place);
        }
    }

    // Core: wallet/rpc/addresses.cpp:300
    fn top_up(&mut self, size: Option<u32>) -> Result<()> {
        let topped_up = self.state.top_up(size)?;
        let done = match self.state.legacy() {
            // Core asks how many keys there are. Without a size it asks for none.
            Some(legacy) => {
                let sets = 1 + u32::from(legacy.chain().is_some());
                self.key_pool_size() >= size.unwrap_or(0).saturating_mul(sets)
            }
            None => topped_up,
        };
        if done {
            Ok(())
        } else {
            Err(WalletError::Wallet("Error refreshing keypool.".into()))
        }
    }

    fn new_keypool(&mut self) -> Result<()> {
        self.legacy_only()?;
        self.state.new_keypool()
    }

    fn is_mine(&self, script: &[u8]) -> IsMine {
        self.state.is_mine(script)
    }

    // Core: wallet/rpc/addresses.cpp:477-535, wallet/receive.cpp:52
    fn address_info(&self, script: &[u8]) -> AddressInfo {
        if let Some(legacy) = self.state.legacy() {
            return self.legacy_address_info(legacy, script);
        }
        let source = self.state.registry().find(script).map(|(source, _)| source);
        let public = self.solving_data(script);
        let origin = match (&public, extract_destination(script)) {
            (Some(public), Some(Destination::PkHash(id))) => {
                let key = public.pubkeys.iter().find(|key| hash160(&key.pubkey) == id);
                key.and_then(|key| key.origin.clone())
            }
            _ => None,
        };
        let label = self.address_book_entry(script).and_then(|entry| entry.label);
        AddressInfo {
            is_mine: self.state.is_mine(script),
            solvable: public.is_some_and(|public| !public.pubkeys.is_empty()),
            parent_descriptor: source.and_then(|s| s.descriptor.normalized(&self.state.params.io)),
            is_change: source.is_some() && label.is_none(),
            timestamp: source
                .filter(|_| origin.is_some())
                .map(|source| source.descriptor.position().created),
            hd_chain_id: None,
            origin,
            label,
        }
    }

    fn set_address_book(
        &mut self,
        script: &[u8],
        label: &str,
        purpose: Option<AddressPurpose>,
    ) -> Result<()> {
        self.state.write(|state| state.set_label(script, label, purpose))
    }

    fn del_address_book(&mut self, script: &[u8]) -> Result<bool> {
        if !self.is_mine(script).is_empty() {
            return Ok(false);
        }
        self.state.write(|state| {
            state.delete_address(script)?;
            let script = script.to_vec();
            state.notify(move |wallet, l| {
                l.address_book_changed(wallet, &script, ChangeType::Deleted);
            });
            Ok(true)
        })
    }

    fn address_book(&self, f: &mut dyn FnMut(&AddressBookEntry)) {
        self.state.address_book().values().for_each(f);
    }

    fn address_book_entry(&self, script: &[u8]) -> Option<AddressBookEntry> {
        self.state.address_book().get(script).cloned()
    }

    fn can_get_addresses(&self, internal: bool) -> bool {
        let pool = if internal {
            Pool::Internal
        } else {
            Pool::External
        };
        if let Some(legacy) = self.state.legacy() {
            return legacy.can_get_addresses(internal, self.state.makes_keys());
        }
        let has_keys = self.state.keys().master().is_some();
        let source = self.state.registry().pool(pool);
        source.is_some_and(|source| source.descriptor.can_get_addresses(has_keys))
    }

    fn parent_descriptors(&self, script: &[u8]) -> Vec<String> {
        let source = self.state.registry().find(script);
        source.map(|(source, _)| source.descriptor.text().to_owned()).into_iter().collect()
    }

    fn key_pool_size(&self) -> u32 {
        match self.state.legacy() {
            Some(legacy) => legacy.pool_sizes().into_iter().map(count).sum(),
            None => self.state.registry().active().map(|s| s.descriptor.key_pool_size()).sum(),
        }
    }

    fn address_groupings(&self) -> Vec<Vec<Script>> {
        Vec::new()
    }

    fn address_balances(&self) -> Vec<(Script, Amount)> {
        Vec::new()
    }

    fn dest_data(&self, script: &[u8], key: &str) -> Option<Vec<u8>> {
        self.state.dest_data(script, key).cloned()
    }

    fn set_dest_data(&mut self, script: &[u8], key: &str, value: Option<&[u8]>) -> Result<()> {
        self.state.write(|state| state.put_dest_data(script, key, value))
    }
}
