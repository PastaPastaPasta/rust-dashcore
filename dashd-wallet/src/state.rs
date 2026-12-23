//! What a wallet has in memory, and the transaction that changes it together with the file.

use std::cell::OnceCell;
use std::collections::BTreeMap;

use dash_consensus::primitives::BlockHash;
use dashd_wallet_api::{
    AddressBookEntry, BlockKey, Script, WalletChain, WalletError, WalletListener,
};
use rusqlite::Connection;

use crate::Result;
use crate::db::Db;
use crate::stored::{
    DestData, LoadError, Stored, delete_address, put_address, put_dest_data, put_flags,
};

/// Called with the wallet's name.
pub(crate) type Notice = Box<dyn Fn(&str, &dyn WalletListener) + Send>;

/// The inverse of one change in memory.
enum Undo {
    Flags(u64),
    AddressBook(Script, Option<AddressBookEntry>),
    DestData(Script, DestData),
}

/// Every change goes through a method that also writes it and records its inverse.
pub(crate) struct WalletState {
    db: Db,
    flags: u64,
    pub version: i32,
    pub locator: Vec<BlockHash>,
    pub last_block: Option<BlockKey>,
    /// In Core's order of addresses, which is that of their scripts.
    address_book: BTreeMap<Script, AddressBookEntry>,
    /// An address without records has no entry.
    dest_data: BTreeMap<Script, DestData>,
    undo: Vec<Undo>,
    notices: Vec<Notice>,
    in_transaction: bool,
    /// The first database error. Nothing is written after it.
    failure: OnceCell<String>,
}

impl WalletState {
    /// Reads the wallet from `db`, whose tables are up to date.
    pub fn load(db: Db, chain: &dyn WalletChain) -> std::result::Result<WalletState, LoadError> {
        let stored = Stored::read(&db.conn)?;
        let last_block = chain.find_locator_fork(&stored.locator).and_then(|height| {
            Some(BlockKey {
                hash: chain.block_hash(height)?,
                height,
            })
        });
        Ok(WalletState {
            db,
            flags: stored.flags,
            version: stored.version,
            locator: stored.locator,
            last_block,
            address_book: stored.address_book,
            dest_data: stored.dest_data,
            undo: Vec::new(),
            notices: Vec::new(),
            in_transaction: false,
            failure: OnceCell::new(),
        })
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
        if let Some(text) = self.failure.get() {
            return Err(WalletError::Database(text.clone()));
        }
        if !self.in_transaction {
            self.sql(|conn| conn.execute_batch("BEGIN IMMEDIATE"))?;
            self.in_transaction = true;
        }
        self.sql(|conn| conn.execute_batch("SAVEPOINT step"))?;
        let (undo, notices) = (self.undo.len(), self.notices.len());
        let out = f(self);
        if out.is_err() {
            self.undo_to(undo);
            self.notices.truncate(notices);
            self.sql(|conn| conn.execute_batch("ROLLBACK TO step"))?;
        }
        self.sql(|conn| conn.execute_batch("RELEASE step"))?;
        out
    }

    fn undo_to(&mut self, len: usize) {
        while self.undo.len() > len {
            match self.undo.pop() {
                Some(Undo::Flags(flags)) => self.flags = flags,
                Some(Undo::AddressBook(script, Some(entry))) => {
                    self.address_book.insert(script, entry);
                }
                Some(Undo::AddressBook(script, None)) => {
                    self.address_book.remove(&script);
                }
                Some(Undo::DestData(script, records)) => self.set_dest_data(script, records),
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

    /// Makes the writes durable, and returns the notices to give once the lock is released. After
    /// a database error that the closure passed over, nothing is written.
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
        Ok(std::mem::take(&mut self.state.notices))
    }
}

impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        self.state.rollback();
    }
}
