use dashd_wallet_api::{ExtStore, ExtTable, WalletError};
use rusqlite::OptionalExtension as _;

use crate::Result;
use crate::ops::Ops;

fn known(table: ExtTable) -> Result<&'static str> {
    if ExtTable::KNOWN.contains(&table.0) {
        return Ok(table.0);
    }
    Err(WalletError::Misc(format!("no wallet table {}", table.0)))
}

impl ExtStore for Ops<'_> {
    fn ext_get(&self, table: ExtTable, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let table = known(table)?;
        self.state.sql(|conn| {
            conn.prepare_cached("SELECT value FROM ext_kv WHERE owner = ?1 AND key = ?2")?
                .query_row((table, key), |row| row.get(0))
                .optional()
        })
    }

    fn ext_put(&mut self, table: ExtTable, key: &[u8], value: &[u8]) -> Result<()> {
        let table = known(table)?;
        self.state.write(|state| {
            state.change(|conn| {
                conn.prepare_cached(
                    "INSERT OR REPLACE INTO ext_kv (owner, key, value) VALUES (?1, ?2, ?3)",
                )?
                .execute((table, key, value))
                .map(drop)
            })
        })
    }

    fn ext_delete(&mut self, table: ExtTable, key: &[u8]) -> Result<bool> {
        let table = known(table)?;
        self.state.write(|state| {
            state.change(|conn| {
                let deleted = conn
                    .prepare_cached("DELETE FROM ext_kv WHERE owner = ?1 AND key = ?2")?
                    .execute((table, key))?;
                Ok(deleted > 0)
            })
        })
    }

    fn ext_scan(
        &self,
        table: ExtTable,
        prefix: &[u8],
        f: &mut dyn FnMut(&[u8], &[u8]) -> bool,
    ) -> Result<()> {
        let table = known(table)?;
        self.state.sql(|conn| {
            let mut statement = conn.prepare_cached(
                "SELECT key, value FROM ext_kv WHERE owner = ?1 AND key >= ?2 ORDER BY key",
            )?;
            let mut rows = statement.query((table, prefix))?;
            while let Some(row) = rows.next()? {
                let key = row.get_ref(0)?.as_blob()?;
                if !key.starts_with(prefix) || !f(key, row.get_ref(1)?.as_blob()?) {
                    break;
                }
            }
            Ok(())
        })
    }
}
