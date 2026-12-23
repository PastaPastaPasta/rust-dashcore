//! [`Registry`]: the wallet's descriptors, and which of them each script and key is of.

use std::collections::{BTreeMap, HashMap};

use dashd_wallet_api::{KeyId, Pool, Script};

use crate::spk::descriptor::{Change, Entry, WalletDescriptor};

/// Core's id of a descriptor.
pub(crate) type SourceId = [u8; 32];

pub(crate) struct Source {
    pub descriptor: WalletDescriptor,
    /// Which of the pools that a wallet makes for itself it is.
    pub own: Pool,
    /// For an active descriptor, whether it gives change addresses.
    pub active: Option<bool>,
}

/// A script's or a key's descriptor, and its index there.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Place {
    source: SourceId,
    index: u32,
}

/// Core's `m_spk_managers` with their `m_map_script_pub_keys` and `m_map_pubkeys`.
#[derive(Default)]
pub(crate) struct Registry {
    sources: BTreeMap<SourceId, Source>,
    scripts: HashMap<Script, Place>,
    keys: HashMap<KeyId, Place>,
    generation: u64,
}

impl Registry {
    /// Takes a descriptor whose scripts are `entries`.
    pub fn insert(&mut self, source: Source, entries: &[Entry]) {
        let id = *source.descriptor.id();
        self.sources.insert(id, source);
        self.add(id, entries);
    }

    fn add(&mut self, source: SourceId, entries: &[Entry]) {
        for entry in entries {
            let place = Place {
                source,
                index: entry.index,
            };
            self.scripts.extend(entry.scripts.iter().map(|script| (script.clone(), place)));
            for id in &entry.key_ids {
                // Any index that gives the key will do.
                self.keys.entry(*id).or_insert(place);
            }
        }
        self.generation += u64::from(!entries.is_empty());
    }

    /// Runs `f` on a descriptor, and takes the scripts of its change. None of the scripts may be
    /// here already.
    pub fn change<T, E>(
        &mut self,
        id: &SourceId,
        f: impl FnOnce(&mut WalletDescriptor) -> Result<(T, Change), E>,
    ) -> Result<(T, Change), E> {
        let source = self.sources.get_mut(id).expect("a descriptor of the wallet");
        let (out, change) = f(&mut source.descriptor)?;
        self.add(*id, &change.entries);
        Ok((out, change))
    }

    /// Takes the last [`change`](Self::change) back.
    pub fn undo(&mut self, id: &SourceId, change: &Change) {
        for entry in &change.entries {
            let place = Place {
                source: *id,
                index: entry.index,
            };
            for script in &entry.scripts {
                self.scripts.remove(script);
            }
            for key in &entry.key_ids {
                if self.keys.get(key) == Some(&place) {
                    self.keys.remove(key);
                }
            }
        }
        self.generation -= u64::from(!change.entries.is_empty());
        let source = self.sources.get_mut(id).expect("a descriptor of the wallet");
        source.descriptor.undo(change);
    }

    /// In Core's order, that of their ids.
    pub fn sources(&self) -> impl Iterator<Item = &Source> {
        self.sources.values()
    }

    fn at(&self, place: &Place) -> (&Source, u32) {
        (&self.sources[&place.source], place.index)
    }

    /// The descriptor that `script` is of, and its index.
    pub fn find(&self, script: &[u8]) -> Option<(&Source, u32)> {
        self.scripts.get(script).map(|place| self.at(place))
    }

    /// The same for a public key, by its id. As in Core, the keys of a multisig are not found.
    pub fn find_key(&self, id: &KeyId) -> Option<(&Source, u32)> {
        self.keys.get(id).map(|place| self.at(place))
    }

    /// `GetActiveScriptPubKeyMans`.
    pub fn active(&self) -> impl Iterator<Item = &Source> {
        self.sources().filter(|source| source.active.is_some())
    }

    /// The descriptor that `pool`'s addresses come from (`GetScriptPubKeyMan(internal)`).
    pub fn pool(&self, pool: Pool) -> Option<&Source> {
        self.sources().find(|source| match pool {
            Pool::External => source.active == Some(false),
            Pool::Internal => source.active == Some(true),
            Pool::CoinJoin => source.own == Pool::CoinJoin,
        })
    }

    pub fn scripts(&self) -> impl Iterator<Item = &Script> {
        self.scripts.keys()
    }

    /// Rises whenever there are more scripts.
    pub fn generation(&self) -> u64 {
        self.generation
    }
}
