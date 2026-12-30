use crate::account::account_collection::{DashpayContactIdentityId, DashpayOurUserIdentityId};
use crate::account::StandardAccountType;
use crate::managed_account::address_pool::{
    DEFAULT_COINJOIN_GAP_LIMIT, DEFAULT_DASHPAY_GAP_LIMIT, DEFAULT_EXTERNAL_GAP_LIMIT,
    DEFAULT_INTERNAL_GAP_LIMIT, DEFAULT_SPECIAL_GAP_LIMIT, DIP17_GAP_LIMIT,
};

use crate::error::Error;
use crate::managed_account::address_pool::{AddressInfo, AddressPoolType};
use crate::{AccountType, AddressPool, ChildIndex, DerivationPath, KeySource};
#[cfg(feature = "bincode")]
use bincode_derive::{Decode, Encode};
use dashcore::ScriptBuf;
#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

/// Managed account type with embedded address pools
#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "bincode", derive(Encode, Decode))]
#[allow(clippy::large_enum_variant)]
pub enum ManagedAccountType {
    /// Standard BIP44 account for regular transactions
    Standard {
        /// Account index
        index: ChildIndex,
        /// Standard account type (BIP44 or BIP32)
        standard_account_type: StandardAccountType,
        /// External (receive) address pool
        external_addresses: AddressPool,
        /// Internal (change) address pool
        internal_addresses: AddressPool,
    },
    /// CoinJoin account for private transactions.
    ///
    /// Dual-pool like `Standard`: Dash Core receives mixed coins on the external branch
    /// (m/9'/coin'/4'/account'/0/index), while DashSync also uses the internal branch
    /// (.../1/index) for mixing-change, so both chains must be watched to see all funds.
    CoinJoin {
        /// Account index
        index: ChildIndex,
        /// External (mixed-coin receive) address pool — .../0/index
        external_addresses: AddressPool,
        /// Internal (mixing-change) address pool — .../1/index
        internal_addresses: AddressPool,
    },
    /// Identity registration funding
    IdentityRegistration {
        /// Identity registration address pool
        addresses: AddressPool,
    },
    /// Identity top-up funding
    IdentityTopUp {
        /// Registration index (which identity this is topping up)
        registration_index: ChildIndex,
        /// Identity top-up address pool
        addresses: AddressPool,
    },
    /// Identity top-up funding not bound to a specific identity
    IdentityTopUpNotBoundToIdentity {
        /// Identity top-up address pool
        addresses: AddressPool,
    },
    /// Identity invitation funding
    IdentityInvitation {
        /// Identity invitation address pool
        addresses: AddressPool,
    },
    /// Asset lock address top-up funding (subfeature 4)
    /// Path: m/9'/coinType'/5'/4'/index'
    AssetLockAddressTopUp {
        /// Asset lock address top-up address pool
        addresses: AddressPool,
    },
    /// Asset lock shielded address top-up funding (subfeature 5)
    /// Path: m/9'/coinType'/5'/5'/index'
    AssetLockShieldedAddressTopUp {
        /// Asset lock shielded address top-up address pool
        addresses: AddressPool,
    },
    /// Provider voting keys (DIP-3)
    /// Path: `m/9'/5'/3'/1'/[key_index]`
    ProviderVotingKeys {
        /// Provider voting keys address pool
        addresses: AddressPool,
    },
    /// Provider owner keys (DIP-3)
    /// Path: `m/9'/5'/3'/2'/[key_index]`
    ProviderOwnerKeys {
        /// Provider owner keys address pool
        addresses: AddressPool,
    },
    /// Provider operator keys (DIP-3)
    /// Path: `m/9'/5'/3'/3'/[key_index]`
    ProviderOperatorKeys {
        /// Provider operator keys address pool
        addresses: AddressPool,
    },
    /// Provider platform P2P keys (DIP-3, ED25519)
    /// Path: `m/9'/5'/3'/4'/[key_index]`
    ProviderPlatformKeys {
        /// Provider platform keys address pool
        addresses: AddressPool,
    },
    /// DashPay receiving funds account (single-pool)
    DashpayReceivingFunds {
        /// Account index
        index: ChildIndex,
        /// Our identity id
        user_identity_id: DashpayOurUserIdentityId,
        /// Contact identity id
        friend_identity_id: DashpayContactIdentityId,
        /// Address pool
        addresses: AddressPool,
    },
    /// DashPay external (watch-only) account (single-pool)
    DashpayExternalAccount {
        /// Account index
        index: ChildIndex,
        /// Our identity id
        user_identity_id: DashpayOurUserIdentityId,
        /// Contact identity id
        friend_identity_id: DashpayContactIdentityId,
        /// Address pool
        addresses: AddressPool,
    },
    /// Platform Payment account (DIP-17)
    /// Path: m/9'/coin_type'/17'/account'/key_class'/index
    /// Address encoding (DIP-18 bech32m) is handled by the Platform repo.
    PlatformPayment {
        /// Account index (hardened)
        account: ChildIndex,
        /// Key class (hardened)
        key_class: ChildIndex,
        /// Platform payment address pool (single pool, non-hardened leaf index)
        addresses: AddressPool,
    },
}

impl ManagedAccountType {
    /// Get the primary index for this account type
    /// Returns None for provider key types and identity types that don't have account indices
    pub fn index(&self) -> Option<ChildIndex> {
        match self {
            Self::Standard {
                index,
                ..
            }
            | Self::CoinJoin {
                index,
                ..
            } => Some(*index),
            // Identity and provider types don't have account indices
            Self::IdentityRegistration {
                ..
            }
            | Self::IdentityTopUp {
                ..
            }
            | Self::IdentityTopUpNotBoundToIdentity {
                ..
            }
            | Self::IdentityInvitation {
                ..
            }
            | Self::AssetLockAddressTopUp {
                ..
            }
            | Self::AssetLockShieldedAddressTopUp {
                ..
            }
            | Self::ProviderVotingKeys {
                ..
            }
            | Self::ProviderOwnerKeys {
                ..
            }
            | Self::ProviderOperatorKeys {
                ..
            }
            | Self::ProviderPlatformKeys {
                ..
            } => None,
            Self::DashpayReceivingFunds {
                index,
                ..
            }
            | Self::DashpayExternalAccount {
                index,
                ..
            } => Some(*index),
            Self::PlatformPayment {
                account,
                ..
            } => Some(*account),
        }
    }

    /// Get the primary index for this account type, returning 0 if none exists
    pub fn index_or_default(&self) -> ChildIndex {
        self.index().unwrap_or(ChildIndex::ZERO)
    }

    /// Get the registration index for identity top-up accounts
    pub fn registration_index(&self) -> Option<ChildIndex> {
        match self {
            Self::IdentityTopUp {
                registration_index,
                ..
            } => Some(*registration_index),
            _ => None,
        }
    }

    /// Get all address pools for this account type
    pub fn address_pools(&self) -> Vec<&AddressPool> {
        match self {
            Self::Standard {
                external_addresses,
                internal_addresses,
                ..
            }
            | Self::CoinJoin {
                external_addresses,
                internal_addresses,
                ..
            } => {
                vec![external_addresses, internal_addresses]
            }
            Self::IdentityRegistration {
                addresses,
                ..
            }
            | Self::IdentityTopUp {
                addresses,
                ..
            }
            | Self::IdentityTopUpNotBoundToIdentity {
                addresses,
                ..
            }
            | Self::IdentityInvitation {
                addresses,
                ..
            }
            | Self::AssetLockAddressTopUp {
                addresses,
                ..
            }
            | Self::AssetLockShieldedAddressTopUp {
                addresses,
                ..
            }
            | Self::ProviderVotingKeys {
                addresses,
                ..
            }
            | Self::ProviderOwnerKeys {
                addresses,
                ..
            }
            | Self::ProviderOperatorKeys {
                addresses,
                ..
            }
            | Self::ProviderPlatformKeys {
                addresses,
                ..
            } => {
                vec![addresses]
            }
            Self::DashpayReceivingFunds {
                addresses,
                ..
            }
            | Self::DashpayExternalAccount {
                addresses,
                ..
            }
            | Self::PlatformPayment {
                addresses,
                ..
            } => vec![addresses],
        }
    }

    /// Get mutable references to all address pools for this account type
    pub fn address_pools_mut(&mut self) -> Vec<&mut AddressPool> {
        match self {
            Self::Standard {
                external_addresses,
                internal_addresses,
                ..
            }
            | Self::CoinJoin {
                external_addresses,
                internal_addresses,
                ..
            } => {
                vec![external_addresses, internal_addresses]
            }
            Self::IdentityRegistration {
                addresses,
                ..
            }
            | Self::IdentityTopUp {
                addresses,
                ..
            }
            | Self::IdentityTopUpNotBoundToIdentity {
                addresses,
                ..
            }
            | Self::IdentityInvitation {
                addresses,
                ..
            }
            | Self::AssetLockAddressTopUp {
                addresses,
                ..
            }
            | Self::AssetLockShieldedAddressTopUp {
                addresses,
                ..
            }
            | Self::ProviderVotingKeys {
                addresses,
                ..
            }
            | Self::ProviderOwnerKeys {
                addresses,
                ..
            }
            | Self::ProviderOperatorKeys {
                addresses,
                ..
            }
            | Self::ProviderPlatformKeys {
                addresses,
                ..
            } => {
                vec![addresses]
            }
            Self::DashpayReceivingFunds {
                addresses,
                ..
            }
            | Self::DashpayExternalAccount {
                addresses,
                ..
            }
            | Self::PlatformPayment {
                addresses,
                ..
            } => vec![addresses],
        }
    }

    /// The external pool, or the only one.
    fn first_pool(&self) -> &AddressPool {
        match self {
            Self::Standard {
                external_addresses,
                ..
            }
            | Self::CoinJoin {
                external_addresses,
                ..
            } => external_addresses,
            Self::IdentityRegistration {
                addresses,
                ..
            }
            | Self::IdentityTopUp {
                addresses,
                ..
            }
            | Self::IdentityTopUpNotBoundToIdentity {
                addresses,
                ..
            }
            | Self::IdentityInvitation {
                addresses,
                ..
            }
            | Self::AssetLockAddressTopUp {
                addresses,
                ..
            }
            | Self::AssetLockShieldedAddressTopUp {
                addresses,
                ..
            }
            | Self::ProviderVotingKeys {
                addresses,
                ..
            }
            | Self::ProviderOwnerKeys {
                addresses,
                ..
            }
            | Self::ProviderOperatorKeys {
                addresses,
                ..
            }
            | Self::ProviderPlatformKeys {
                addresses,
                ..
            }
            | Self::DashpayReceivingFunds {
                addresses,
                ..
            }
            | Self::DashpayExternalAccount {
                addresses,
                ..
            }
            | Self::PlatformPayment {
                addresses,
                ..
            } => addresses,
        }
    }

    /// The internal pool of an account that has two.
    fn second_pool(&self) -> Option<&AddressPool> {
        match self {
            Self::Standard {
                internal_addresses,
                ..
            }
            | Self::CoinJoin {
                internal_addresses,
                ..
            } => Some(internal_addresses),
            _ => None,
        }
    }

    fn first_pool_mut(&mut self) -> &mut AddressPool {
        match self {
            Self::Standard {
                external_addresses,
                ..
            }
            | Self::CoinJoin {
                external_addresses,
                ..
            } => external_addresses,
            Self::IdentityRegistration {
                addresses,
                ..
            }
            | Self::IdentityTopUp {
                addresses,
                ..
            }
            | Self::IdentityTopUpNotBoundToIdentity {
                addresses,
                ..
            }
            | Self::IdentityInvitation {
                addresses,
                ..
            }
            | Self::AssetLockAddressTopUp {
                addresses,
                ..
            }
            | Self::AssetLockShieldedAddressTopUp {
                addresses,
                ..
            }
            | Self::ProviderVotingKeys {
                addresses,
                ..
            }
            | Self::ProviderOwnerKeys {
                addresses,
                ..
            }
            | Self::ProviderOperatorKeys {
                addresses,
                ..
            }
            | Self::ProviderPlatformKeys {
                addresses,
                ..
            }
            | Self::DashpayReceivingFunds {
                addresses,
                ..
            }
            | Self::DashpayExternalAccount {
                addresses,
                ..
            }
            | Self::PlatformPayment {
                addresses,
                ..
            } => addresses,
        }
    }

    fn second_pool_mut(&mut self) -> Option<&mut AddressPool> {
        match self {
            Self::Standard {
                internal_addresses,
                ..
            }
            | Self::CoinJoin {
                internal_addresses,
                ..
            } => Some(internal_addresses),
            _ => None,
        }
    }

    /// Derives the addresses each pool needs next. Returns each with the type of its pool. A pool
    /// whose derivation fails is left out.
    pub(crate) fn maintain_gap_limits(
        &mut self,
        key_source: &KeySource,
    ) -> Vec<(AddressPoolType, AddressInfo)> {
        let owner = self.to_account_type();
        let derived = derive_next(self.first_pool_mut(), &owner, key_source, Vec::new());
        match self.second_pool_mut() {
            Some(pool) => derive_next(pool, &owner, key_source, derived),
            None => derived,
        }
    }

    /// Extends each pool to its gap limit. Returns whether that derived anything. Fails at the
    /// first pool that cannot be extended.
    pub(crate) fn extend_pools(&mut self, key_source: &KeySource) -> Result<bool, Error> {
        let first = self.first_pool_mut().maintain_gap_limit(key_source)?;
        let second = match self.second_pool_mut() {
            Some(pool) => pool.maintain_gap_limit(key_source)?,
            None => Vec::new(),
        };
        Ok(!first.is_empty() || !second.is_empty())
    }

    /// Sets the gap limit of each pool. Returns the addresses this derived. Fails at the first
    /// pool that cannot be extended.
    pub(crate) fn set_gap_limits(
        &mut self,
        gap_limit: u32,
        key_source: &KeySource,
    ) -> Result<Vec<AddressInfo>, Error> {
        let mut generated = self.first_pool_mut().set_gap_limit(gap_limit, key_source)?;
        if let Some(pool) = self.second_pool_mut() {
            generated.extend(pool.set_gap_limit(gap_limit, key_source)?);
        }
        Ok(generated)
    }

    /// Derives the addresses of each pool up to and including `last_index`. Fails at the first
    /// pool that cannot be extended.
    pub(crate) fn generate_up_to(
        &mut self,
        last_index: u32,
        key_source: &KeySource,
    ) -> Result<(), Error> {
        self.first_pool_mut().generate_up_to(last_index, key_source)?;
        if let Some(pool) = self.second_pool_mut() {
            pool.generate_up_to(last_index, key_source)?;
        }
        Ok(())
    }

    /// Check if an address belongs to this account type
    pub fn contains_address(&self, address: &crate::Address) -> bool {
        self.first_pool().contains_address(address)
            || match self.second_pool() {
                Some(pool) => pool.contains_address(address),
                None => false,
            }
    }

    /// Whether this is the DashPay account with `index` that receives from a contact.
    pub(crate) fn is_receiving_contact(&self, wanted: &ChildIndex) -> bool {
        match self {
            Self::DashpayReceivingFunds {
                index,
                ..
            } => index == wanted,
            _ => false,
        }
    }

    /// Whether this is the DashPay account with `index` that watches a contact's addresses.
    pub(crate) fn is_external_contact(&self, wanted: &ChildIndex) -> bool {
        match self {
            Self::DashpayExternalAccount {
                index,
                ..
            } => index == wanted,
            _ => false,
        }
    }

    /// Whether one of `infos` is an address of this account type.
    pub(crate) fn contains_any(&self, infos: &[AddressInfo]) -> bool {
        let mut index = 0;
        while index < infos.len() && !self.contains_address(&infos[index].address) {
            index += 1;
        }
        index < infos.len()
    }

    /// Check if a script pubkey belongs to this account type
    pub fn contains_script_pub_key(&self, script_pubkey: &ScriptBuf) -> bool {
        self.first_pool().contains_script_pubkey(script_pubkey)
            || match self.second_pool() {
                Some(pool) => pool.contains_script_pubkey(script_pubkey),
                None => false,
            }
    }

    /// Get the derivation path for an address if it belongs to this account type
    pub fn get_address_derivation_path(&self, address: &crate::Address) -> Option<DerivationPath> {
        for pool in self.address_pools() {
            if let Some(info) = pool.address_info(address) {
                return Some(info.path.clone());
            }
        }
        None
    }

    /// Get address info for a given address
    pub fn get_address_info(&self, address: &crate::Address) -> Option<AddressInfo> {
        match self.first_pool().address_info(address) {
            Some(info) => Some(info.clone()),
            None => match self.second_pool() {
                Some(pool) => pool.address_info(address).cloned(),
                None => None,
            },
        }
    }

    /// Mark an address as used
    pub fn mark_address_used(&mut self, address: &crate::Address) -> bool {
        self.first_pool_mut().mark_used(address)
            || match self.second_pool_mut() {
                Some(pool) => pool.mark_used(address),
                None => false,
            }
    }

    /// Get all addresses from all pools
    pub fn all_addresses(&self) -> Vec<crate::Address> {
        let mut addresses = self.first_pool().all_addresses();
        if let Some(pool) = self.second_pool() {
            addresses.extend(pool.all_addresses());
        }
        addresses
    }

    /// Get cached scriptPubKey bytes for every address across all pools.
    pub fn all_script_pubkeys(&self) -> Vec<ScriptBuf> {
        let mut scripts = self.first_pool().all_script_pubkeys();
        if let Some(pool) = self.second_pool() {
            scripts.extend(pool.all_script_pubkeys());
        }
        scripts
    }

    /// Is this account a chain owned by a DashPay contact rather than by
    /// this wallet? See [`AccountType::is_contact_owned`] — this is the
    /// same predicate viewed from the managed side.
    pub fn is_contact_owned(&self) -> bool {
        self.to_account_type().is_contact_owned()
    }

    /// Get the account type as the original enum
    pub fn to_account_type(&self) -> AccountType {
        match self {
            Self::Standard {
                index,
                standard_account_type,
                ..
            } => AccountType::Standard {
                index: *index,
                standard_account_type: *standard_account_type,
            },
            Self::CoinJoin {
                index,
                ..
            } => AccountType::CoinJoin {
                index: *index,
            },
            Self::IdentityRegistration {
                ..
            } => AccountType::IdentityRegistration,
            Self::IdentityTopUp {
                registration_index,
                ..
            } => AccountType::IdentityTopUp {
                registration_index: *registration_index,
            },
            Self::IdentityTopUpNotBoundToIdentity {
                ..
            } => AccountType::IdentityTopUpNotBoundToIdentity,
            Self::IdentityInvitation {
                ..
            } => AccountType::IdentityInvitation,
            Self::AssetLockAddressTopUp {
                ..
            } => AccountType::AssetLockAddressTopUp,
            Self::AssetLockShieldedAddressTopUp {
                ..
            } => AccountType::AssetLockShieldedAddressTopUp,
            Self::ProviderVotingKeys {
                ..
            } => AccountType::ProviderVotingKeys,
            Self::ProviderOwnerKeys {
                ..
            } => AccountType::ProviderOwnerKeys,
            Self::ProviderOperatorKeys {
                ..
            } => AccountType::ProviderOperatorKeys,
            Self::ProviderPlatformKeys {
                ..
            } => AccountType::ProviderPlatformKeys,
            Self::DashpayReceivingFunds {
                index,
                user_identity_id,
                friend_identity_id,
                ..
            } => AccountType::DashpayReceivingFunds {
                index: *index,
                user_identity_id: *user_identity_id,
                friend_identity_id: *friend_identity_id,
            },
            Self::DashpayExternalAccount {
                index,
                user_identity_id,
                friend_identity_id,
                ..
            } => AccountType::DashpayExternalAccount {
                index: *index,
                user_identity_id: *user_identity_id,
                friend_identity_id: *friend_identity_id,
            },
            Self::PlatformPayment {
                account: account_index,
                key_class,
                ..
            } => AccountType::PlatformPayment {
                account: *account_index,
                key_class: *key_class,
            },
        }
    }

    /// Build a single address pool for `account_type` (single-pool account types). The pool path
    /// is the account's derivation path
    pub(crate) fn single_pool(
        account_type: AccountType,
        pool_type: AddressPoolType,
        gap_limit: u32,
        network: crate::Network,
        key_source: &crate::KeySource,
    ) -> Result<AddressPool, crate::error::Error> {
        let path = account_type.derivation_path(network);

        AddressPool::new(path, pool_type, gap_limit, network, key_source)
    }

    /// Build the external (`.../0/index`) and internal (`.../1/index`) pools for a dual-pool
    /// account type. Both branches derive from the account's path.
    pub(crate) fn dual_pools(
        account_type: AccountType,
        external_gap_limit: u32,
        internal_gap_limit: u32,
        network: crate::Network,
        key_source: &crate::KeySource,
    ) -> Result<(AddressPool, AddressPool), crate::error::Error> {
        let base_path = account_type.derivation_path(network);

        let mut external_path = base_path.clone();
        external_path.push(crate::bip32::ChildNumber::Normal(ChildIndex::ZERO));
        let external = AddressPool::new(
            external_path,
            AddressPoolType::External,
            external_gap_limit,
            network,
            key_source,
        )?;

        let mut internal_path = base_path;
        internal_path.push(crate::bip32::ChildNumber::Normal(ChildIndex::new_const(1)));
        let internal = AddressPool::new(
            internal_path,
            AddressPoolType::Internal,
            internal_gap_limit,
            network,
            key_source,
        )?;

        Ok((external, internal))
    }

    /// Create a ManagedAccountType from an AccountType with address pools
    pub fn from_account_type(
        account_type: AccountType,
        network: crate::Network,
        key_source: &crate::KeySource,
    ) -> Result<Self, crate::error::Error> {
        match account_type {
            AccountType::Standard {
                index,
                standard_account_type,
            } => {
                let (external_addresses, internal_addresses) = Self::dual_pools(
                    account_type,
                    DEFAULT_EXTERNAL_GAP_LIMIT,
                    DEFAULT_INTERNAL_GAP_LIMIT,
                    network,
                    key_source,
                )?;
                Ok(Self::Standard {
                    index,
                    standard_account_type,
                    external_addresses,
                    internal_addresses,
                })
            }
            AccountType::CoinJoin {
                index,
            } => {
                // Dual-pool: Dash Core receives mixed coins on the external branch
                // (m/9'/coin'/4'/account'/0/index); DashSync also uses the internal branch
                // (.../1/index) for mixing-change. Watch both so no funds are missed.
                let (external_addresses, internal_addresses) = Self::dual_pools(
                    account_type,
                    DEFAULT_COINJOIN_GAP_LIMIT,
                    DEFAULT_COINJOIN_GAP_LIMIT,
                    network,
                    key_source,
                )?;
                Ok(Self::CoinJoin {
                    index,
                    external_addresses,
                    internal_addresses,
                })
            }
            AccountType::IdentityRegistration => {
                let pool = Self::single_pool(
                    account_type,
                    AddressPoolType::Absent,
                    DEFAULT_SPECIAL_GAP_LIMIT,
                    network,
                    key_source,
                )?;

                Ok(Self::IdentityRegistration {
                    addresses: pool,
                })
            }
            AccountType::IdentityTopUp {
                registration_index,
            } => {
                let pool = Self::single_pool(
                    account_type,
                    AddressPoolType::Absent,
                    DEFAULT_SPECIAL_GAP_LIMIT,
                    network,
                    key_source,
                )?;

                Ok(Self::IdentityTopUp {
                    registration_index,
                    addresses: pool,
                })
            }
            AccountType::IdentityTopUpNotBoundToIdentity => {
                let pool = Self::single_pool(
                    account_type,
                    AddressPoolType::Absent,
                    DEFAULT_SPECIAL_GAP_LIMIT,
                    network,
                    key_source,
                )?;

                Ok(Self::IdentityTopUpNotBoundToIdentity {
                    addresses: pool,
                })
            }
            AccountType::IdentityInvitation => {
                let pool = Self::single_pool(
                    account_type,
                    AddressPoolType::Absent,
                    DEFAULT_SPECIAL_GAP_LIMIT,
                    network,
                    key_source,
                )?;

                Ok(Self::IdentityInvitation {
                    addresses: pool,
                })
            }
            AccountType::AssetLockAddressTopUp => {
                let pool = Self::single_pool(
                    account_type,
                    AddressPoolType::Absent,
                    DEFAULT_SPECIAL_GAP_LIMIT,
                    network,
                    key_source,
                )?;

                Ok(Self::AssetLockAddressTopUp {
                    addresses: pool,
                })
            }
            AccountType::AssetLockShieldedAddressTopUp => {
                let pool = Self::single_pool(
                    account_type,
                    AddressPoolType::Absent,
                    DEFAULT_SPECIAL_GAP_LIMIT,
                    network,
                    key_source,
                )?;

                Ok(Self::AssetLockShieldedAddressTopUp {
                    addresses: pool,
                })
            }
            AccountType::ProviderVotingKeys => {
                let pool = Self::single_pool(
                    account_type,
                    AddressPoolType::Absent,
                    DEFAULT_SPECIAL_GAP_LIMIT,
                    network,
                    key_source,
                )?;

                Ok(Self::ProviderVotingKeys {
                    addresses: pool,
                })
            }
            AccountType::ProviderOwnerKeys => {
                let pool = Self::single_pool(
                    account_type,
                    AddressPoolType::Absent,
                    DEFAULT_SPECIAL_GAP_LIMIT,
                    network,
                    key_source,
                )?;

                Ok(Self::ProviderOwnerKeys {
                    addresses: pool,
                })
            }
            AccountType::ProviderOperatorKeys => {
                let pool = Self::single_pool(
                    account_type,
                    AddressPoolType::Absent,
                    DEFAULT_SPECIAL_GAP_LIMIT,
                    network,
                    key_source,
                )?;

                Ok(Self::ProviderOperatorKeys {
                    addresses: pool,
                })
            }
            AccountType::ProviderPlatformKeys => {
                let pool = Self::single_pool(
                    account_type,
                    AddressPoolType::AbsentHardened,
                    DEFAULT_SPECIAL_GAP_LIMIT,
                    network,
                    key_source,
                )?;

                Ok(Self::ProviderPlatformKeys {
                    addresses: pool,
                })
            }
            AccountType::DashpayReceivingFunds {
                index,
                user_identity_id,
                friend_identity_id,
            } => {
                let pool = Self::single_pool(
                    account_type,
                    AddressPoolType::Absent,
                    DEFAULT_DASHPAY_GAP_LIMIT,
                    network,
                    key_source,
                )?;
                Ok(Self::DashpayReceivingFunds {
                    index,
                    user_identity_id,
                    friend_identity_id,
                    addresses: pool,
                })
            }
            AccountType::DashpayExternalAccount {
                index,
                user_identity_id,
                friend_identity_id,
            } => {
                let pool = Self::single_pool(
                    account_type,
                    AddressPoolType::Absent,
                    DEFAULT_DASHPAY_GAP_LIMIT,
                    network,
                    key_source,
                )?;
                Ok(Self::DashpayExternalAccount {
                    index,
                    user_identity_id,
                    friend_identity_id,
                    addresses: pool,
                })
            }
            AccountType::PlatformPayment {
                account: account_index,
                key_class,
            } => {
                // DIP-17: m/9'/coin_type'/17'/account'/key_class'/index
                let pool = Self::single_pool(
                    account_type,
                    AddressPoolType::Absent,
                    DIP17_GAP_LIMIT,
                    network,
                    key_source,
                )?;
                Ok(Self::PlatformPayment {
                    account: account_index,
                    key_class,
                    addresses: pool,
                })
            }
        }
    }
}

/// `derived` followed by the addresses `pool` needs next.
fn derive_next(
    pool: &mut AddressPool,
    owner: &AccountType,
    key_source: &KeySource,
    mut derived: Vec<(AddressPoolType, AddressInfo)>,
) -> Vec<(AddressPoolType, AddressInfo)> {
    let pool_type = pool.pool_type();
    match pool.maintain_gap_limit(key_source) {
        Ok(infos) => {
            for info in infos {
                derived.push((pool_type, info));
            }
        }
        Err(error) => log_failed_derivation(owner, pool_type, &error),
    }
    derived
}

fn log_failed_derivation(owner: &AccountType, pool_type: AddressPoolType, error: &Error) {
    tracing::error!(
        account_type = ?owner,
        ?pool_type,
        %error,
        "Failed to maintain gap limit for address pool"
    );
}
