use crate::error::WalletError;

/// Key-value tables for the wallet's other owners (CoinJoin, governance, the importers).
pub trait ExtStore {
    fn ext_get(&self, table: ExtTable, key: &[u8]) -> Result<Option<Vec<u8>>, WalletError>;

    fn ext_put(&mut self, table: ExtTable, key: &[u8], value: &[u8]) -> Result<(), WalletError>;

    /// False when there was no such key.
    fn ext_delete(&mut self, table: ExtTable, key: &[u8]) -> Result<bool, WalletError>;

    /// Keys and values under `prefix`, ascending, until `f` returns false.
    fn ext_scan(
        &self,
        table: ExtTable,
        prefix: &[u8],
        f: &mut dyn FnMut(&[u8], &[u8]) -> bool,
    ) -> Result<(), WalletError>;
}

/// A table by name; one that is not [`KNOWN`](Self::KNOWN) is an error.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ExtTable(pub &'static str);

impl ExtTable {
    pub const KNOWN: [&'static str; 5] =
        ["cj_salt", "cj_pending_obs", "gov_objects", "platform_data", "imp_report"];
}
