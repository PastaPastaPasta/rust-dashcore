use dashd_wallet_api::{
    AddressBookEntry, AddressInfo, AddressOps, AddressPurpose, Amount, ChangeType, IsMine, Pool,
    Reserved, Script, WalletError,
};

use crate::ops::Ops;
use crate::{Result, later};

/// What a wallet without keys says to a request for an address.
// Core: wallet/wallet.cpp:2734
fn no_addresses<T>() -> Result<T> {
    Err(WalletError::KeypoolRanOut("Error: No addresses available.".into()))
}

impl AddressOps for Ops<'_> {
    fn new_destination(&mut self, _label: &str, _: Option<AddressPurpose>) -> Result<Script> {
        no_addresses()
    }

    fn new_change_destination(&mut self) -> Result<Script> {
        no_addresses()
    }

    fn reserve_destination(&mut self, _pool: Pool) -> Result<Reserved> {
        no_addresses()
    }

    fn keep_destination(&mut self, _reserved: Reserved) -> Result<()> {
        Err(WalletError::Misc("the key is not reserved".into()))
    }

    fn return_destination(&mut self, _reserved: Reserved) {}

    fn top_up(&mut self, _size: Option<u32>) -> Result<()> {
        Ok(())
    }

    fn new_keypool(&mut self) -> Result<()> {
        later("a legacy key pool", "8")
    }

    fn is_mine(&self, _script: &[u8]) -> IsMine {
        IsMine::empty()
    }

    fn address_info(&self, script: &[u8]) -> AddressInfo {
        AddressInfo {
            is_mine: IsMine::empty(),
            solvable: false,
            parent_descriptor: None,
            is_change: false,
            timestamp: None,
            hd_chain_id: None,
            origin: None,
            label: self.address_book_entry(script).and_then(|entry| entry.label),
        }
    }

    fn set_address_book(
        &mut self,
        script: &[u8],
        label: &str,
        purpose: Option<AddressPurpose>,
    ) -> Result<()> {
        self.state.write(|state| {
            let old = state.address_book().get(script);
            let change = match old {
                Some(entry) if !entry.is_change() => ChangeType::Updated,
                _ => ChangeType::New,
            };
            let purpose = purpose.or(old.and_then(|entry| entry.purpose));
            state.put_address(AddressBookEntry {
                script: script.to_vec(),
                label: Some(label.to_owned()),
                purpose,
            })?;
            let script = script.to_vec();
            state.notify(move |wallet, l| l.address_book_changed(wallet, &script, change));
            Ok(())
        })
    }

    fn del_address_book(&mut self, script: &[u8]) -> Result<bool> {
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

    fn can_get_addresses(&self, _internal: bool) -> bool {
        false
    }

    fn parent_descriptors(&self, _script: &[u8]) -> Vec<String> {
        Vec::new()
    }

    fn key_pool_size(&self) -> u32 {
        0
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
