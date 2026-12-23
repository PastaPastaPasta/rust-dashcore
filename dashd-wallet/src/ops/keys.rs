use dash_signing::key_io::hash160;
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

    fn solving_data(&self, script: &[u8]) -> Option<SolvingData> {
        let (source, index) = self.state.registry().find(script)?;
        source.descriptor.solving_data(index)
    }

    fn with_signing_data(
        &self,
        scripts: &[&[u8]],
        use_: KeyUse,
        f: &mut dyn FnMut(&SigningData),
    ) -> Result<()> {
        let mut public = SolvingData::default();
        let mut keys: Vec<WalletKey> = Vec::new();
        let places = scripts.iter().flat_map(|script| self.state.registry().find_all(script));
        for (source, index) in places {
            self.require(use_)?;
            let found = source.descriptor.solving_data(index).unwrap_or_default();
            for script in found.redeem_scripts {
                if !public.redeem_scripts.contains(&script) {
                    public.redeem_scripts.push(script);
                }
            }
            for key in found.pubkeys {
                if !public.pubkeys.iter().any(|known| known.pubkey == key.pubkey) {
                    public.pubkeys.push(key);
                }
            }
            for key in source.descriptor.signing_keys(index, &self.state.keys().of_source(source)) {
                if !keys.iter().any(|known| known.key_id() == key.key_id()) {
                    keys.push(key);
                }
            }
        }
        f(&SigningData::new(public, keys));
        Ok(())
    }

    fn with_key(&self, id: &KeyId, use_: KeyUse, f: &mut dyn FnMut(&WalletKey)) -> Result<bool> {
        let Some((source, index)) = self.state.registry().find_key(id) else {
            return Ok(false);
        };
        self.require(use_)?;
        let keys = source.descriptor.signing_keys(index, &self.state.keys().of_source(source));
        let key = keys.iter().find(|key| key.key_id() == *id);
        key.map(f);
        Ok(key.is_some())
    }

    fn pubkey(&self, id: &KeyId) -> Option<PubKeyInfo> {
        let (source, index) = self.state.registry().find_key(id)?;
        let public = source.descriptor.solving_data(index)?;
        public.pubkeys.into_iter().find(|key| hash160(&key.pubkey) == *id)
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

    fn import_descriptor(&mut self, descriptor: &DescriptorImport) -> Result<ImportOutcome> {
        let outcome = self.state.import_descriptor(descriptor)?;
        self.owe_scan(self.state.birth_time(descriptor.timestamp))?;
        Ok(outcome)
    }

    fn descriptors(
        &self,
        with_secrets: bool,
        f: &mut dyn FnMut(&DescriptorInfo, Option<Mnemonic<'_>>),
    ) -> Result<()> {
        if with_secrets {
            self.require(KeyUse::Export)?;
        }
        let (keys, io) = (self.state.keys(), &self.state.params.io);
        let mnemonic = with_secrets.then(|| keys.mnemonic()).flatten();
        let coin_type = self.state.params.coin_type;
        let paths = [format!("/9h/{coin_type}h/4h/0h"), format!("/9'/{coin_type}'/4'/0'")];
        for source in self.state.registry().sources() {
            let descriptor = &source.descriptor;
            let text = match with_secrets {
                true => descriptor
                    .with_secrets(&keys.of_source(source), io)
                    .map(|mut text| std::mem::take(&mut *text)),
                false => descriptor.normalized(io),
            };
            let text =
                text.ok_or_else(|| WalletError::Wallet("Can't get descriptor string.".into()))?;
            let coinjoin =
                descriptor.has_output_type() && paths.iter().any(|path| text.contains(path));
            let position = descriptor.position();
            // An index is below 2^31, and so is the end but for a range of all of them.
            let int = |index: u32| i32::try_from(index).unwrap_or(i32::MAX);
            let info = DescriptorInfo {
                descriptor: text,
                timestamp: position.created,
                active: source.active.is_some(),
                internal: source.active,
                range: descriptor
                    .is_range()
                    .then(|| (int(position.range_start), int(position.range_end))),
                next_index: descriptor.is_range().then(|| int(position.next_index)),
                coinjoin,
            };
            let mnemonic = mnemonic.as_ref().filter(|_| source.own.is_some());
            f(&info, mnemonic.map(|(mnemonic, passphrase)| (mnemonic, passphrase)));
        }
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
        let mut active = self.state.registry().active().peekable();
        active.peek().is_some() && active.all(|source| source.descriptor.is_range())
    }

    fn with_hd_secrets(&self, _f: &mut dyn FnMut(&HdSecrets)) -> Result<bool> {
        Ok(false)
    }

    fn dump(&self, _f: &mut dyn FnMut(DumpEntry<'_>)) -> Result<()> {
        Ok(())
    }
}
