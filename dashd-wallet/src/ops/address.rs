use dash_signing::key_io::{Destination, extract_destination, hash160};
use dashd_wallet_api::{
    AddressBookEntry, AddressInfo, AddressOps, AddressPurpose, Amount, ChangeType, IsMine,
    KeyOps as _, Pool, Reserved, Script, WalletError,
};

use crate::ops::Ops;
use crate::{Result, later};

impl AddressOps for Ops<'_> {
    fn new_destination(&mut self, label: &str, purpose: Option<AddressPurpose>) -> Result<Script> {
        self.state.write(|state| {
            let (_, _, script) = state.hand_out(Pool::External)?;
            state.set_label(&script, label, purpose.or(Some(AddressPurpose::Receive)))?;
            Ok(script)
        })
    }

    fn new_change_destination(&mut self) -> Result<Script> {
        Ok(self.state.hand_out(Pool::Internal)?.2)
    }

    fn reserve_destination(&mut self, pool: Pool) -> Result<Reserved> {
        self.state.write(|state| {
            let handed_out = state.hand_out(pool)?;
            let (id, index, script) = handed_out.clone();
            let source = state.registry().get(&id);
            let public = source.and_then(|source| source.descriptor.solving_data(index));
            // Any key of a script with several.
            let Some(key) = public.and_then(|mut public| public.pubkeys.pop()) else {
                return Err(WalletError::Misc("the address has no public key".into()));
            };
            Ok(Reserved::new(script, key.pubkey, state.reserve(handed_out)))
        })
    }

    fn keep_destination(&mut self, reserved: Reserved) -> Result<()> {
        match self.state.take_reserved(reserved.token(), &reserved.script) {
            Some(_) => Ok(()),
            None => Err(WalletError::Misc("the key is not reserved".into())),
        }
    }

    fn return_destination(&mut self, reserved: Reserved) {
        if let Some((id, index)) = self.state.take_reserved(reserved.token(), &reserved.script) {
            // An error has failed the wallet, and the commit gives it.
            let _ = self.state.give_back(&id, index);
        }
    }

    // Core: wallet/rpc/addresses.cpp:297-301
    fn top_up(&mut self, size: Option<u32>) -> Result<()> {
        self.state.top_up(size)?;
        // Only what was asked for by number has to be there.
        let wanted = u64::from(size.unwrap_or(0)) * (1 + u64::from(self.hd_enabled()));
        let pools = self.state.registry().active();
        if pools.map(|pool| u64::from(pool.descriptor.key_pool_size())).sum::<u64>() < wanted {
            return Err(WalletError::Wallet("Error refreshing keypool.".into()));
        }
        Ok(())
    }

    fn new_keypool(&mut self) -> Result<()> {
        later("a legacy key pool", "8")
    }

    fn is_mine(&self, script: &[u8]) -> IsMine {
        self.state.is_mine(script)
    }

    // Core: wallet/rpc/addresses.cpp:477-535, wallet/receive.cpp:52
    fn address_info(&self, script: &[u8]) -> AddressInfo {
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
        let source = self.state.registry().pool(pool);
        source.is_some_and(|source| {
            source.descriptor.can_get_addresses(self.state.keys().has_keys(source))
        })
    }

    fn parent_descriptors(&self, script: &[u8]) -> Vec<String> {
        let sources = self.state.registry().find_all(script);
        sources.map(|(source, _)| source.descriptor.text().to_owned()).collect()
    }

    fn key_pool_size(&self) -> u32 {
        self.state.registry().active().map(|source| source.descriptor.key_pool_size()).sum()
    }

    fn address_groupings(&self) -> Vec<Vec<Script>> {
        self.state.address_groupings()
    }

    fn address_balances(&self) -> Vec<(Script, Amount)> {
        self.state.address_balances()
    }

    fn dest_data(&self, script: &[u8], key: &str) -> Option<Vec<u8>> {
        self.state.dest_data(script, key).cloned()
    }

    fn set_dest_data(&mut self, script: &[u8], key: &str, value: Option<&[u8]>) -> Result<()> {
        self.state.write(|state| state.put_dest_data(script, key, value))
    }
}
