//! What a wallet has in memory, and the transaction that changes it together with the file.

use std::cell::{LazyCell, OnceCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use dash_consensus::primitives::BlockHash;
use dashd_wallet_api::{
    AddressBookEntry, AddressPurpose, Amount, BlockKey, ChangeType, MonitorSet, Pool, Script,
    WalletChain, WalletError, WalletKey, WalletKind, WalletListener, flags,
};
use rusqlite::Connection;

use crate::Result;
use crate::db::Db;
use crate::keys::{Keystore, random_key};
use crate::ledger::{self, Broadcast, Ledger};
use crate::spk::descriptor::{Change, FindKey, WalletDescriptor};
use crate::spk::legacy::pool::NewKeys;
use crate::spk::legacy::{self, LegacyKeys, Slot};
use crate::spk::registry::{Registry, SourceId};
use crate::spk::{SpkParams, rows};
use crate::stored::{
    DestData, LoadError, Stored, delete_address, kind_of, put_address, put_dest_data, put_flags,
    put_locator,
};

/// `-maxtxfee`.
// Core: wallet/wallet.h:124
pub(crate) const MAX_TX_FEE: Amount = 10_000_000;

/// Called with the wallet's name.
pub(crate) type Notice = Box<dyn Fn(&str, &dyn WalletListener) + Send>;

/// The inverse of one change in memory.
enum Undo {
    Flags(u64),
    Locator(Vec<BlockHash>),
    LastBlock(Option<BlockKey>),
    AddressBook(Script, Option<AddressBookEntry>),
    DestData(Script, DestData),
    Descriptor(SourceId, Change),
    Legacy(legacy::Change),
    Keys(Box<Keystore>),
    Sources(Box<Registry>),
    ImportGeneration(u64),
    Reserved(u64, Option<Place>),
    Ledger(ledger::Undo),
}

/// Where an address that was handed out is from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Place {
    /// An index of a descriptor.
    Descriptor(SourceId, u32),
    /// An index of a legacy wallet's key pool.
    Legacy(i64),
}

/// `CanGenerateKeys` of a legacy wallet.
// Core: wallet/scriptpubkeyman.cpp:1409
fn makes_keys(wallet_flags: u64) -> bool {
    wallet_flags & (flags::DISABLE_PRIVATE_KEYS | flags::BLANK_WALLET) == 0
}

/// Every change goes through a method that also writes it and records its inverse.
pub(crate) struct WalletState {
    db: Db,
    name: String,
    chain: Arc<dyn WalletChain>,
    flags: u64,
    pub version: i32,
    locator: Vec<BlockHash>,
    /// Not stored: a load finds it from the locator.
    last_block: Option<BlockKey>,
    /// In Core's order of addresses, which is that of their scripts.
    address_book: BTreeMap<Script, AddressBookEntry>,
    /// An address without records has no entry.
    dest_data: BTreeMap<Script, DestData>,
    pub params: Arc<SpkParams>,
    keys: Keystore,
    registry: Registry,
    /// The keys and scripts of a legacy wallet, which has no descriptors.
    legacy: Option<LegacyKeys>,
    import_generation: u64,
    /// The addresses that are neither kept nor returned yet, by token.
    reserved: HashMap<u64, Place>,
    /// It only rises, so that a token of a write that was undone stays without an index.
    next_token: u64,
    ledger: Ledger,
    /// `m_best_block_time`: when the chain last had a new tip, by the node's clock.
    // Core: wallet/wallet.h:348
    best_block_time: i64,
    undo: Vec<Undo>,
    notices: Vec<Notice>,
    broadcasts: Vec<Broadcast>,
    in_transaction: bool,
    /// The first database error. Nothing is written after it.
    failure: OnceCell<String>,
}

impl WalletState {
    /// Reads the wallet from `db`, whose tables are up to date.
    pub fn load(
        db: Db,
        name: &str,
        chain: Arc<dyn WalletChain>,
        params: Arc<SpkParams>,
    ) -> std::result::Result<WalletState, LoadError> {
        let stored = Stored::read(&db.conn)?;
        let keys = Keystore::read(&db.conn, stored.flags)?;
        let (registry, legacy) = match kind_of(stored.flags) {
            WalletKind::Descriptor => (rows::read(&db.conn, &keys, &params)?, None),
            WalletKind::Legacy => {
                (Registry::default(), Some(LegacyKeys::read(&db.conn, &keys, &params)?))
            }
        };
        if keys.master().is_some()
            && stored.flags & (flags::BLANK_WALLET | flags::DISABLE_PRIVATE_KEYS) != 0
        {
            return Err(LoadError::Corrupt);
        }
        let last_block = chain.find_locator_fork(&stored.locator).and_then(|height| {
            Some(BlockKey {
                hash: chain.block_hash(height)?,
                height,
            })
        });
        let mut state = WalletState {
            ledger: Ledger::load(&db.conn, &*chain, last_block)?,
            db,
            name: name.to_owned(),
            chain,
            flags: stored.flags,
            version: stored.version,
            locator: stored.locator,
            last_block,
            address_book: stored.address_book,
            dest_data: stored.dest_data,
            params,
            keys,
            registry,
            legacy,
            import_generation: 0,
            reserved: HashMap::new(),
            next_token: 0,
            best_block_time: 0,
            undo: Vec::new(),
            notices: Vec::new(),
            broadcasts: Vec::new(),
            in_transaction: false,
            failure: OnceCell::new(),
        };
        state.find_utxos();
        state.undo.clear();
        Ok(state)
    }

    /// `GetDisplayName`, which starts the wallet's log lines.
    // Core: wallet/wallet.h:1140
    pub fn tag(&self) -> String {
        match &*self.name {
            "" => "[default wallet]".into(),
            name => format!("[{name}]"),
        }
    }

    pub fn chain(&self) -> &dyn WalletChain {
        &*self.chain
    }

    pub fn flags(&self) -> u64 {
        self.flags
    }

    pub fn set_flags(&mut self, flags: u64) -> Result<()> {
        self.change(|conn| put_flags(conn, flags))?;
        self.undo.push(Undo::Flags(self.flags));
        self.flags = flags;
        Ok(())
    }

    /// Where a load goes on from.
    pub fn locator(&self) -> &[BlockHash] {
        &self.locator
    }

    pub fn put_locator(&mut self, locator: &[BlockHash]) -> Result<()> {
        if self.locator != locator {
            self.change(|conn| put_locator(conn, locator))?;
            self.undo.push(Undo::Locator(std::mem::replace(&mut self.locator, locator.into())));
        }
        Ok(())
    }

    pub fn last_block(&self) -> Option<BlockKey> {
        self.last_block
    }

    pub fn move_forward(&mut self, to: BlockKey) {
        if self.last_block.is_none_or(|last| last.height < to.height) {
            self.undo.push(Undo::LastBlock(self.last_block.replace(to)));
        }
    }

    pub fn move_back(&mut self, to: BlockKey) {
        if self.last_block.is_none_or(|last| last.height > to.height) {
            self.undo.push(Undo::LastBlock(self.last_block.replace(to)));
        }
    }

    pub fn last_block_time(&self) -> i64 {
        self.best_block_time
    }

    // Core: wallet/wallet.cpp:1647
    pub fn tip_updated(&mut self) {
        self.best_block_time = self.chain.now();
    }

    pub fn address_book(&self) -> &BTreeMap<Script, AddressBookEntry> {
        &self.address_book
    }

    pub fn put_address(&mut self, entry: AddressBookEntry) -> Result<()> {
        self.change(|conn| put_address(conn, &entry))?;
        let script = entry.script.clone();
        let old = self.address_book.insert(script.clone(), entry);
        self.undo.push(Undo::AddressBook(script, old));
        Ok(())
    }

    /// `SetAddressBook`; the purpose stays as it is when `None`.
    // Core: wallet/wallet.cpp:2638
    pub fn set_label(
        &mut self,
        script: &[u8],
        label: &str,
        purpose: Option<AddressPurpose>,
    ) -> Result<()> {
        let old = self.address_book.get(script);
        let change = match old {
            Some(entry) if !entry.is_change() => ChangeType::Updated,
            _ => ChangeType::New,
        };
        let purpose = purpose.or(old.and_then(|entry| entry.purpose));
        self.put_address(AddressBookEntry {
            script: script.to_vec(),
            label: Some(label.to_owned()),
            purpose,
        })?;
        let script = script.to_vec();
        self.notify(move |wallet, l| l.address_book_changed(wallet, &script, change));
        Ok(())
    }

    pub fn delete_address(&mut self, script: &[u8]) -> Result<()> {
        self.change(|conn| delete_address(conn, script))?;
        if let Some(old) = self.address_book.remove(script) {
            self.undo.push(Undo::AddressBook(script.to_vec(), Some(old)));
        }
        if let Some(old) = self.dest_data.remove(script) {
            self.undo.push(Undo::DestData(script.to_vec(), old));
        }
        Ok(())
    }

    pub fn dest_data(&self, script: &[u8], key: &str) -> Option<&Vec<u8>> {
        self.dest_data.get(script)?.get(key)
    }

    /// Writes a record, or removes it when `value` is `None`.
    pub fn put_dest_data(&mut self, script: &[u8], key: &str, value: Option<&[u8]>) -> Result<()> {
        self.change(|conn| put_dest_data(conn, script, key, value))?;
        let old = self.dest_data.get(script).cloned().unwrap_or_default();
        let mut new = old.clone();
        match value {
            Some(value) => new.insert(key.to_owned(), value.to_vec()),
            None => new.remove(key),
        };
        self.set_dest_data(script.to_vec(), new);
        self.undo.push(Undo::DestData(script.to_vec(), old));
        Ok(())
    }

    fn set_dest_data(&mut self, script: Script, records: DestData) {
        if records.is_empty() {
            self.dest_data.remove(&script);
        } else {
            self.dest_data.insert(script, records);
        }
    }

    pub fn keys(&self) -> &Keystore {
        &self.keys
    }

    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    pub fn legacy(&self) -> Option<&LegacyKeys> {
        self.legacy.as_ref()
    }

    pub fn makes_keys(&self) -> bool {
        makes_keys(self.flags)
    }

    /// `IsHDEnabled`.
    // Core: wallet/wallet.cpp:1752
    pub fn hd_enabled(&self) -> bool {
        if let Some(legacy) = &self.legacy {
            return legacy.chain().is_some();
        }
        let mut active = self.registry.active().peekable();
        active.peek().is_some() && active.all(|source| source.descriptor.is_range())
    }

    pub fn now(&self) -> i64 {
        self.chain.now()
    }

    pub fn monitor_set(&self) -> MonitorSet {
        let (scripts, generation) = match &self.legacy {
            Some(legacy) => (legacy.monitored().into_iter().collect(), legacy.generation()),
            None => (self.registry.scripts().cloned().collect(), self.registry.generation()),
        };
        MonitorSet {
            scripts,
            generation,
            import_generation: self.import_generation,
            ..MonitorSet::default()
        }
    }

    /// Notes that scripts come from outside a block or a transaction.
    pub fn note_import(&mut self) {
        self.undo.push(Undo::ImportGeneration(self.import_generation));
        self.import_generation += 1;
    }

    /// Puts `keys` in the place of the keystore, whose loose keys they have.
    pub fn replace_keys(&mut self, keys: Keystore) -> Result<()> {
        self.change(|conn| keys.write(conn))?;
        let old = std::mem::replace(&mut self.keys, keys);
        self.undo.push(Undo::Keys(Box::new(old)));
        Ok(())
    }

    /// Makes the descriptors of a wallet that had no seed until now.
    pub fn create_descriptors(&mut self) -> Result<()> {
        let now = self.now();
        self.change(|conn| rows::create(conn, &self.keys, &self.params, now))?;
        let read = rows::read(&self.db.conn, &self.keys, &self.params)
            .map_err(|e| WalletError::Database(e.to_string()))?;
        let old = std::mem::replace(&mut self.registry, read);
        self.undo.push(Undo::Sources(Box::new(old)));
        self.note_import();
        let scripts: Vec<_> = self.registry.scripts().cloned().collect();
        self.added(scripts, self.registry.generation());
        Ok(())
    }

    /// Tells the listeners of new scripts to look for.
    fn added(&mut self, scripts: Vec<Script>, generation: u64) {
        if !scripts.is_empty() {
            self.notify(move |wallet, l| l.scripts_added(wallet, &scripts, generation));
        }
    }

    /// Runs `f`, one call that changes a legacy wallet's keys, with what the wallet can do about
    /// new ones, and writes the change. `secrets` has at least the secret keys of the loose keys
    /// that it adds. On Err the caller's [`write`](Self::write) undoes it.
    pub fn change_legacy<T>(
        &mut self,
        mut secrets: Vec<WalletKey>,
        f: impl FnOnce(&mut LegacyKeys, NewKeys<'_>) -> (T, legacy::Change),
    ) -> Result<T> {
        let keys = &self.keys;
        let chains = LazyCell::new(|| {
            let account = keys.account(Pool::External)?;
            Some([account.derive(0)?, account.derive(1)?])
        });
        let mut make = |place: Option<legacy::HdPlace>| match place {
            Some(place) => {
                let chain = &chains.as_ref()?[usize::from(place.internal)];
                Some(chain.derive(place.index)?.pubkey.serialize().to_vec())
            }
            None => {
                let key = random_key();
                let pubkey = key.pubkey().to_vec();
                secrets.push(key);
                Some(pubkey)
            }
        };
        let new_keys = if makes_keys(self.flags) {
            NewKeys::From(&mut make)
        } else {
            NewKeys::Never
        };
        let all = self.legacy.as_mut().expect("a legacy wallet");
        let (out, change) = f(all, new_keys);
        if change.slots().is_empty() {
            return Ok(out);
        }
        let mut loose: HashSet<_> = change.new_loose_keys(all).collect();
        secrets.retain(|key| loose.remove(&key.key_id()));
        let (scripts, generation) = (all.new_scripts(&change), all.generation());
        // Core: wallet/scriptpubkeyman.cpp:484, :1126, :1713. A key alone does not do it.
        let filled = change.slots().iter().any(|slot| {
            matches!(slot, Slot::Watched(..) | Slot::RedeemScript(..) | Slot::Chain(_))
        });
        let pool = change.slots().iter().any(|slot| matches!(slot, Slot::Pool(..)));
        self.undo.push(Undo::Legacy(change));
        self.keys.import(&secrets)?;
        if let (Some(Undo::Legacy(change)), Some(all)) = (self.undo.last(), &self.legacy) {
            self.change(|conn| all.put(conn, &self.keys, change))?;
        }
        if filled && self.flags & flags::BLANK_WALLET != 0 {
            self.set_flags(self.flags & !flags::BLANK_WALLET)?;
        }
        self.added(scripts, generation);
        if pool {
            self.notify(|wallet, l| l.can_get_addresses_changed(wallet));
        }
        Ok(out)
    }

    /// Runs `f`, which changes the descriptor `id` or fails and leaves it as it was, and writes
    /// the change. The outer error is the database's.
    pub fn change_descriptor<T, E>(
        &mut self,
        id: &SourceId,
        f: impl FnOnce(&mut WalletDescriptor, FindKey<'_>) -> std::result::Result<(T, Change), E>,
    ) -> Result<std::result::Result<T, E>> {
        let keys = &self.keys;
        let done = self.registry.change(id, |descriptor| f(descriptor, &|id| keys.key(id)));
        let (out, change) = match done {
            Ok(done) => done,
            Err(e) => return Ok(Err(e)),
        };
        if change.after != change.before {
            if let Err(e) = self.change(|conn| rows::put_change(conn, id, &change)) {
                self.registry.undo(id, &change);
                return Err(e);
            }
            let scripts: Vec<_> =
                change.entries.iter().flat_map(|entry| &entry.scripts).cloned().collect();
            self.undo.push(Undo::Descriptor(*id, change));
            self.added(scripts, self.registry.generation());
            self.notify(|wallet, l| l.can_get_addresses_changed(wallet));
        }
        Ok(Ok(out))
    }

    /// Notes an address that was handed out for now, and gives the token to find it by.
    pub fn reserve(&mut self, place: Place) -> u64 {
        let token = self.next_token;
        self.next_token += 1;
        self.reserved.insert(token, place);
        self.undo.push(Undo::Reserved(token, None));
        token
    }

    /// The place of a token that was not taken before, if it is that of `script`. Another wallet,
    /// or this one before it was loaded, may have given the same token for another script.
    pub fn take_reserved(&mut self, token: u64, script: &[u8]) -> Option<Place> {
        let place = *self.reserved.get(&token)?;
        let is_there = match (&self.legacy, place) {
            (Some(legacy), Place::Legacy(index)) => {
                legacy.pool_key(index).is_some_and(|key| legacy::p2pkh(&key.id) == script)
            }
            (None, Place::Descriptor(id, index)) => self
                .registry
                .find(script)
                .is_some_and(|(source, at)| (*source.descriptor.id(), at) == (id, index)),
            _ => false,
        };
        if !is_there {
            return None;
        }
        self.reserved.remove(&token);
        self.undo.push(Undo::Reserved(token, Some(place)));
        Some(place)
    }

    pub fn ledger(&self) -> &Ledger {
        &self.ledger
    }

    /// Makes one change, whose inverse `f` returns; false when there was nothing to change.
    pub fn change_ledger(&mut self, f: impl FnOnce(&mut Ledger) -> Option<ledger::Undo>) -> bool {
        let undo = f(&mut self.ledger);
        let changed = undo.is_some();
        self.undo.extend(undo.map(Undo::Ledger));
        changed
    }

    /// Queues a transaction for the mempool, for when the write that is under way is committed.
    pub fn broadcast(&mut self, broadcast: Broadcast) {
        self.broadcasts.push(broadcast);
    }

    pub fn notify(&mut self, notice: impl Fn(&str, &dyn WalletListener) + Send + 'static) {
        self.notices.push(Box::new(notice));
    }

    /// Runs `f` on the database. An error fails the wallet.
    pub fn sql<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Result<T> {
        f(&self.db.conn).map_err(|e| {
            tracing::error!("Wallet database {}: {e}", self.db.file().display());
            let text = self.failure.get_or_init(|| {
                format!("The wallet's database failed: {e}. Unload the wallet and load it again.")
            });
            WalletError::Database(text.clone())
        })
    }

    /// Err once the database has failed.
    pub fn check(&self) -> Result<()> {
        match self.failure.get() {
            Some(text) => Err(WalletError::Database(text.clone())),
            None => Ok(()),
        }
    }

    /// Changes the database inside [`write`](Self::write). Elsewhere SQLite would commit it at
    /// once, and a rollback would undo it in memory only. The same goes for a change after an error,
    /// since SQLite ends the transaction itself after some.
    pub fn change<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Result<T> {
        assert!(self.in_transaction, "a change outside `write`");
        if let Some(text) = self.failure.get() {
            return Err(WalletError::Database(text.clone()));
        }
        self.sql(f)
    }

    /// One write: when `f` returns Err, nothing of it stays, in the file or in memory.
    pub fn write<T>(&mut self, f: impl FnOnce(&mut WalletState) -> Result<T>) -> Result<T> {
        self.check()?;
        if !self.in_transaction {
            self.sql(|conn| conn.execute_batch("BEGIN IMMEDIATE"))?;
            self.in_transaction = true;
        }
        self.sql(|conn| conn.execute_batch("SAVEPOINT step"))?;
        let undo = self.undo.len();
        let (notices, broadcasts) = (self.notices.len(), self.broadcasts.len());
        let out = f(self);
        if out.is_err() {
            self.undo_to(undo);
            self.notices.truncate(notices);
            self.broadcasts.truncate(broadcasts);
            self.sql(|conn| conn.execute_batch("ROLLBACK TO step"))?;
        }
        self.sql(|conn| conn.execute_batch("RELEASE step"))?;
        out
    }

    fn undo_to(&mut self, len: usize) {
        while self.undo.len() > len {
            match self.undo.pop() {
                Some(Undo::Flags(flags)) => self.flags = flags,
                Some(Undo::Locator(locator)) => self.locator = locator,
                Some(Undo::LastBlock(last)) => self.last_block = last,
                Some(Undo::AddressBook(script, Some(entry))) => {
                    self.address_book.insert(script, entry);
                }
                Some(Undo::AddressBook(script, None)) => {
                    self.address_book.remove(&script);
                }
                Some(Undo::DestData(script, records)) => self.set_dest_data(script, records),
                Some(Undo::Descriptor(id, change)) => self.registry.undo(&id, &change),
                Some(Undo::Legacy(change)) => {
                    let all = self.legacy.as_mut().expect("a legacy wallet");
                    for id in change.new_loose_keys(all) {
                        self.keys.forget(&id);
                    }
                    all.undo(change);
                }
                Some(Undo::Keys(keys)) => self.keys = *keys,
                Some(Undo::Sources(old)) => self.registry = *old,
                Some(Undo::ImportGeneration(generation)) => self.import_generation = generation,
                Some(Undo::Reserved(token, Some(place))) => {
                    self.reserved.insert(token, place);
                }
                Some(Undo::Reserved(token, None)) => {
                    self.reserved.remove(&token);
                }
                Some(Undo::Ledger(change)) => self.ledger.undo(change),
                None => {}
            }
        }
    }

    fn rollback(&mut self) {
        // SQLite ends the transaction itself after some errors.
        if std::mem::take(&mut self.in_transaction) && !self.db.conn.is_autocommit() {
            let _ = self.sql(|conn| conn.execute_batch("ROLLBACK"));
        }
        self.undo_to(0);
        self.notices.clear();
        self.broadcasts.clear();
    }
}

/// The writes of one [`Wallet::with`](dashd_wallet_api::Wallet::with). Dropping it without
/// [`commit`](Self::commit) undoes them.
pub(crate) struct Transaction<'a> {
    state: &'a mut WalletState,
    had_failed: bool,
}

impl<'a> Transaction<'a> {
    pub fn new(state: &'a mut WalletState) -> Transaction<'a> {
        Transaction {
            had_failed: state.failure.get().is_some(),
            state,
        }
    }

    pub fn state(&mut self) -> &mut WalletState {
        self.state
    }

    /// Makes the writes durable, submits the transactions that wait for that, and returns the
    /// notices to give once the lock is released. After a database error that the closure passed
    /// over, nothing is written.
    pub fn commit(self) -> Result<Vec<Notice>> {
        if let Some(text) = self.state.failure.get()
            && !self.had_failed
        {
            return Err(WalletError::Database(text.clone()));
        }
        if self.state.in_transaction {
            self.state.sql(|conn| conn.execute_batch("COMMIT"))?;
            self.state.in_transaction = false;
        }
        self.state.undo.clear();
        let queued = std::mem::take(&mut self.state.broadcasts);
        self.state.submit(queued, MAX_TX_FEE);
        self.state.undo.clear();
        Ok(std::mem::take(&mut self.state.notices))
    }
}

impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        self.state.rollback();
    }
}
