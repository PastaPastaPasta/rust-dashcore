use dashd_wallet_api::{
    Birth, DescriptorImport, DescriptorInfo, DumpEntry, HdInfo, HdSecrets, ImportOutcome, KeyId,
    KeyOps, KeyOrigin, KeyUse, LockState, Mnemonic, PubKeyInfo, SecretBytes, SigningData,
    SolvingData, Wallet as _, WalletError, WalletKey, WalletKind,
};

use crate::ops::Ops;
use crate::{Result, later};

impl Ops<'_> {
    fn no_legacy_import<T>(&self) -> Result<T> {
        self.legacy_only()?;
        later("imports into a legacy wallet", "8")
    }

    // Core: wallet/wallet.cpp:1936-1973, where each import returns false
    fn legacy_only(&self) -> Result<()> {
        match self.wallet.kind() {
            WalletKind::Legacy => Ok(()),
            WalletKind::Descriptor => {
                Err(WalletError::Wallet("This type of wallet does not support this command".into()))
            }
        }
    }
}

impl KeyOps for Ops<'_> {
    fn lock_state(&self) -> LockState {
        LockState::Unencrypted
    }

    fn require(&self, _use: KeyUse) -> Result<()> {
        Ok(())
    }

    fn unlocked_until(&self) -> i64 {
        0
    }

    fn solving_data(&self, _script: &[u8]) -> Option<SolvingData> {
        None
    }

    fn with_signing_data(
        &self,
        _scripts: &[&[u8]],
        _use: KeyUse,
        f: &mut dyn FnMut(&SigningData),
    ) -> Result<()> {
        f(&SigningData::new(SolvingData::default(), Vec::new()));
        Ok(())
    }

    fn with_key(&self, _id: &KeyId, _use: KeyUse, _f: &mut dyn FnMut(&WalletKey)) -> Result<bool> {
        Ok(false)
    }

    fn pubkey(&self, _id: &KeyId) -> Option<PubKeyInfo> {
        None
    }

    fn import_key(&mut self, _key: &WalletKey, _birth: Birth) -> Result<ImportOutcome> {
        self.no_legacy_import()
    }

    fn import_keys(
        &mut self,
        _keys: &mut dyn Iterator<Item = (WalletKey, Birth)>,
    ) -> Result<Vec<ImportOutcome>> {
        self.no_legacy_import()
    }

    fn import_pubkey(&mut self, _pubkey: &[u8], _birth: Birth) -> Result<ImportOutcome> {
        self.no_legacy_import()
    }

    fn import_script(
        &mut self,
        _script: &[u8],
        _p2sh: bool,
        _birth: Birth,
    ) -> Result<Vec<ImportOutcome>> {
        self.no_legacy_import()
    }

    fn add_redeem_script(&mut self, _script: &[u8]) -> Result<()> {
        self.no_legacy_import()
    }

    fn import_scripts(&mut self, _scripts: &[&[u8]], _timestamp: i64) -> Result<()> {
        self.no_legacy_import()
    }

    fn import_pubkeys(
        &mut self,
        _keys: &[PubKeyInfo],
        _add_keypool: bool,
        _internal: bool,
        _timestamp: i64,
    ) -> Result<()> {
        self.no_legacy_import()
    }

    fn set_key_origins(&mut self, _origins: &[(KeyId, KeyOrigin)]) -> Result<()> {
        self.legacy_only()
    }

    fn import_script_pubkeys(
        &mut self,
        _label: Option<&str>,
        _scripts: &[&[u8]],
        _have_solving_data: bool,
        _timestamp: i64,
    ) -> Result<()> {
        self.no_legacy_import()
    }

    fn import_descriptor(&mut self, _descriptor: &DescriptorImport) -> Result<ImportOutcome> {
        later("imported descriptors", "6")
    }

    fn descriptors(
        &self,
        _with_secrets: bool,
        _f: &mut dyn FnMut(&DescriptorInfo, Option<Mnemonic<'_>>),
    ) -> Result<()> {
        Ok(())
    }

    fn have_watch_only(&self) -> bool {
        false
    }

    fn hd_info(&self) -> Option<HdInfo> {
        None
    }

    fn set_hd_seed(&mut self, _seed: Option<&SecretBytes>, _new_keypool: bool) -> Result<()> {
        later("a legacy HD chain", "8")
    }

    fn upgrade_to_hd(
        &mut self,
        _mnemonic: Option<&SecretBytes>,
        _passphrase: Option<&SecretBytes>,
    ) -> Result<()> {
        later("a legacy HD chain", "8")
    }

    fn hd_enabled(&self) -> bool {
        false
    }

    fn with_hd_secrets(&self, _f: &mut dyn FnMut(&HdSecrets)) -> Result<bool> {
        Ok(false)
    }

    fn dump(&self, _f: &mut dyn FnMut(DumpEntry<'_>)) -> Result<()> {
        Ok(())
    }
}
