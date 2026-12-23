//! The `descriptors` and `scripts` rows.

use std::collections::HashMap;
use std::thread;

use dash_signing::descriptor::DescriptorCache;
use dashd_wallet_api::{Pool, Script};
use rusqlite::{Connection, Error, Row};

use crate::keys::Keystore;
use crate::spk::SpkParams;
use crate::spk::descriptor::{Change, Entry, Position, WalletDescriptor};
use crate::spk::registry::{Registry, Source, SourceId};
use crate::stored::LoadError;

const POOLS: [Pool; 3] = [Pool::External, Pool::Internal, Pool::CoinJoin];

/// How many threads derive the scripts of a wallet that loads.
const THREADS: u32 = 4;

/// `backing_account` and `backing_chain`: 0 is the first BIP44 account, 1 the CoinJoin account.
fn backing(pool: Pool) -> (u32, u32) {
    match pool {
        Pool::External => (0, 0),
        Pool::Internal => (0, 1),
        Pool::CoinJoin => (1, 0),
    }
}

/// Core leaves the CoinJoin descriptor inactive.
fn internal(pool: Pool) -> Option<bool> {
    match pool {
        Pool::External => Some(false),
        Pool::Internal => Some(true),
        Pool::CoinJoin => None,
    }
}

/// Writes the descriptors of a new wallet, each with a full pool, if it has a seed.
// Core: wallet/wallet.cpp:4440-4462, wallet/scriptpubkeyman.cpp:2535-2592
pub(crate) fn create(
    conn: &Connection,
    keys: &Keystore,
    params: &SpkParams,
    now: i64,
) -> rusqlite::Result<()> {
    let Some(master) = keys.master() else {
        return Ok(());
    };
    for pool in POOLS {
        let mut descriptor = WalletDescriptor::own(pool, master, params.coin_type, now, &params.io);
        let change = descriptor
            .top_up(params.keypool, &|id| keys.key(id))
            .map_err(|e| Error::ToSqlConversionFailure(e.into()))?;
        let (account, chain) = backing(pool);
        let internal = internal(pool);
        conn.execute(
            "INSERT INTO descriptors (id, descriptor, range_start, range_end, next_index, created,
                 active, internal, label, backing_account, backing_chain, xpubs, secret_key_ids)
             VALUES (?1, ?2, 0, 0, 0, 0, ?3, ?4, '', ?5, ?6, x'', x'')",
            (descriptor.id(), descriptor.text(), internal.is_some(), internal, account, chain),
        )?;
        put_change(conn, descriptor.id(), &change)?;
    }
    Ok(())
}

/// Writes what a call changed of a descriptor.
pub(crate) fn put_change(
    conn: &Connection,
    id: &SourceId,
    change: &Change,
) -> rusqlite::Result<()> {
    let mut insert = conn.prepare_cached(
        "INSERT INTO scripts (script, source, idx, pubkeys) VALUES (?1, ?2, ?3, ?4)",
    )?;
    for entry in &change.entries {
        for script in &entry.scripts {
            insert.execute((script, id, entry.index, entry.pubkeys.concat()))?;
        }
    }
    let Position {
        created,
        range_start,
        range_end,
        next_index,
    } = change.after;
    conn.prepare_cached(
        "UPDATE descriptors SET range_start = ?2, range_end = ?3, next_index = ?4, created = ?5
         WHERE id = ?1",
    )?
    .execute((id, range_start, range_end, next_index, created))?;
    if let Some(xpubs) = &change.xpubs {
        conn.execute("UPDATE descriptors SET xpubs = ?2 WHERE id = ?1", (id, xpubs))?;
    }
    Ok(())
}

/// A `scripts` row: its descriptor, its index and the keys in it.
type ScriptRow = (SourceId, u32, Vec<u8>);

/// Reads the descriptors. Their scripts are derived again, and the `scripts` rows must be just
/// those: the rows alone never say what is the wallet's.
pub(crate) fn read(
    conn: &Connection,
    keys: &Keystore,
    params: &SpkParams,
) -> Result<Registry, LoadError> {
    let mut scripts = script_rows(conn)?;
    let mut registry = Registry::default();
    let mut pools = Vec::new();
    let mut statement = conn.prepare(
        "SELECT id, descriptor, range_start, range_end, next_index, created, active, internal,
             backing_account, backing_chain, xpubs
         FROM descriptors",
    )?;
    let mut count = conn.prepare("SELECT count(*) FROM scripts WHERE source = ?1")?;
    let mut rows = statement.query(())?;
    while let Some(row) = rows.next()? {
        let source = source(row, params)?;
        let descriptor = &source.descriptor;
        let (text, xpubs) = own(source.own, keys, params).ok_or(LoadError::Registry)?;
        let stored: u32 = count.query_row((descriptor.id(),), |row| row.get(0))?;
        // The row alone must not say which addresses a locked wallet hands out. And a wrong range
        // could be 2^31 indexes long, so its length comes before the derivation.
        if descriptor.text() != text
            || descriptor.xpubs() != xpubs
            || descriptor.position().range_end != stored
        {
            return Err(LoadError::Registry);
        }
        // The keystore has the accounts beside the seed. Err: the wallet is locked.
        if descriptor.matches_keys(&|id| keys.key(id)) == Ok(false) {
            return Err(LoadError::Registry);
        }
        let entries = derive(descriptor).ok_or(LoadError::Registry)?;
        for entry in &entries {
            let row = (*descriptor.id(), entry.index, entry.pubkeys.concat());
            if entry.scripts.iter().any(|script| scripts.remove(script).as_ref() != Some(&row)) {
                return Err(LoadError::Registry);
            }
        }
        pools.push(source.own);
        registry.insert(source, &entries);
    }
    let complete = match keys.master() {
        Some(_) => pools.len() == POOLS.len() && POOLS.iter().all(|pool| pools.contains(pool)),
        None => pools.is_empty(),
    };
    if !complete || !scripts.is_empty() {
        return Err(LoadError::Registry);
    }
    Ok(registry)
}

fn script_rows(conn: &Connection) -> Result<HashMap<Script, ScriptRow>, LoadError> {
    let mut statement = conn.prepare("SELECT script, source, idx, pubkeys FROM scripts")?;
    let rows = statement
        .query_map((), |row| Ok((row.get(0)?, (row.get(1)?, row.get(2)?, row.get(3)?))))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

fn source(row: &Row<'_>, params: &SpkParams) -> Result<Source, LoadError> {
    let position = Position {
        range_start: row.get(2)?,
        range_end: row.get(3)?,
        next_index: row.get(4)?,
        created: row.get(5)?,
    };
    let text: String = row.get(1)?;
    let xpubs: Vec<u8> = row.get(10)?;
    let descriptor = WalletDescriptor::load(&text, position, &xpubs, &params.io)
        .map_err(|_| LoadError::Corrupt)?;
    let stored = (row.get(8)?, row.get(9)?);
    let own = POOLS.into_iter().find(|pool| backing(*pool) == stored).ok_or(LoadError::Corrupt)?;
    let (is_active, active): (bool, Option<bool>) = (row.get(6)?, row.get(7)?);
    if *descriptor.id() != row.get::<_, SourceId>(0)?
        || active != internal(own)
        || is_active != active.is_some()
    {
        return Err(LoadError::Corrupt);
    }
    Ok(Source {
        descriptor,
        own,
        active,
    })
}

/// Every script of a descriptor.
fn derive(descriptor: &WalletDescriptor) -> Option<Vec<Entry>> {
    let end = descriptor.position().range_end;
    let step = end.div_ceil(THREADS).max(1);
    thread::scope(|scope| {
        let parts: Vec<_> = (0..end)
            .step_by(step as usize)
            .map(|start| scope.spawn(move || descriptor.entries(start..end.min(start + step))))
            .collect();
        let mut entries = Vec::with_capacity(end as usize);
        for part in parts {
            entries.append(&mut part.join().expect("deriving does not panic")?);
        }
        Some(entries)
    })
}

/// The string and the [`xpubs`](WalletDescriptor::xpubs) of one of the wallet's own descriptors,
/// from its master key and its account.
fn own(pool: Pool, keys: &Keystore, params: &SpkParams) -> Option<(String, Vec<u8>)> {
    let descriptor = WalletDescriptor::own(pool, keys.master()?, params.coin_type, 0, &params.io);
    let account = keys.account(pool)?;
    let (_, chain) = backing(pool);
    let mut cache = DescriptorCache::default();
    cache.set_parent(0, account.derive(chain)?);
    cache.set_last_hardened(0, account);
    Some((descriptor.text().to_owned(), cache.encode_xpubs()))
}
