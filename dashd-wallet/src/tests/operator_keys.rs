//! The operator keys for masternodes: Core's `platformkeys_tests.cpp`, and how a wallet learns which
//! of them were used.
// Core: v24.1 wallet/test/platformkeys_tests.cpp

use std::path::Path;
use std::sync::Arc;

use dash_consensus::TxRef;
use dash_consensus::primitives::{Transaction, Tx, TxType};
use dash_params::ChainSetup;
use dash_signing::descriptor::hex;
use dash_signing::script::parse_hex;
use dashd_wallet_api::fake::FakeChain;
use dashd_wallet_api::{
    Birth, CreateOptions, DescriptorImport, HdSecrets, KeyUse, MempoolRemovalReason, RescanRequest,
    SecretBytes, Wallet, WalletChain as _, WalletError, WalletLoader as _, flags, with_ops,
};
use tempfile::TempDir;

use super::{KEYPOOL, TABLE, blank, code_and_text, config, create_legacy, open_on, params};
use crate::keys::reference::{bip39_seed, core_seed, operator_key};
use crate::keys::{HdDefaults, Keystore, OperatorAccount};
use crate::{ServiceConfig, WalletService};

const REGTEST: &str = "similar behave slot swim scissors throw planet view ghost laugh drift calm";
const PUBKEYS: &[u8] = b"operatorkeys/pubkeys";
const NEXT_INDEX: &[u8] = b"operatorkeys/next_index";
const KEY_0: &str = "60a5ae2824bf8dcd7b37b751b73ba419d0ebfe6f6f58aaf6a26eaa9ec43fd686";
const KEY_1: &str = "51a5ec2e84ef20a7ab8cb6b7d591711604973abc2528ebb7cd2ae835833eb1c5";

fn account(phrase: &str, passphrase: &str, coin_type: u32) -> OperatorAccount {
    let params: Arc<ChainSetup> = params();
    let keys = Keystore::empty(false, &params);
    let keys = keys.with_mnemonic(phrase.as_bytes(), passphrase.as_bytes(), 128).expect("a phrase");
    let secrets = keys.own_secrets(KeyUse::General).expect("is open");
    keys.operator_account(&secrets, coin_type).expect("is its own")
}

fn public_key(index: u32) -> [u8; 48] {
    account(REGTEST, "", 1).public_keys(index, 1).expect("derives")[0]
}

#[test]
fn the_keys_are_those_of_the_mobile_wallets() {
    const DASHSYNC: &str =
        "enemy check owner stumble unaware debris suffer peanut good fabric bleak outside";
    const DASHJ: &str =
        "bundle liberty enlist super solution elder minor shell fold vivid multiply throw";
    let vectors = [
        (
            (DASHSYNC, "", 1, 0),
            "344e7bf67fddf1c2d2f629f2392ce2b4af99393cd8a4c70d4bbaef7aaf4c364b",
            "957b10706659e25eb362b5d902d809f9160b1688e201ee6e94b40f9b5062d7074683ef05a2d5efb7793c47059c878dfa",
        ),
        (
            (DASHJ, "", 1, 0),
            "392e5db8a1fb59608723c9d77320909924dbb06e397ce195429a1c4a7fcefb45",
            "8cb6db5b5827e24138abb32e3476c5c7768bda0431c78030d62e9c5b107d3d73f5c78043401c5e8ad8f21a460a02bbbe",
        ),
        (
            (DASHSYNC, "", 5, 0),
            "0461b8370ac28e7d7c453ab769d6edc97e9a79e400ae100bfbbf7ea9d834fd2c",
            "aefa464e7d58cfd90f3bb1bac18598928ffc7c112d4c64455c0ec72915fcab770a402c439ccc728288f3369ebbd530a5",
        ),
        (
            (DASHSYNC, "", 1, 1),
            "25abfe0eeb4535a8e07d6c56f524296111b52bf42751e0d27809d1b991b3ea7e",
            "",
        ),
        (
            (DASHSYNC, "", 1, 2),
            "385f03e9082612ff2db91b0d6eeddbe6c4e810deb867aaebcbd2976e7d762d57",
            "",
        ),
        (
            (REGTEST, "", 1, 0),
            KEY_0,
            "a5776ac29c3f02a57157d05303248615ce4676a8fc06e61602ecc5cf3d6c0ecbf6a438edd5b6f3d51941cea51894065b",
        ),
        ((REGTEST, "", 1, 1), KEY_1, ""),
        (
            (REGTEST, "custom-passphrase", 1, 0),
            "6ab36f50b340904e85d52fbab8223459b1d0b415ac950d7c02eb2b1503d808a4",
            "",
        ),
    ];
    for ((phrase, passphrase, coin_type, index), secret, public) in vectors {
        let account = account(phrase, passphrase, coin_type);
        assert_eq!(hex(account.secret_key(index).expect("derives").as_bytes()), secret);
        if !public.is_empty() {
            let keys = account.public_keys(index, 1).expect("derives");
            assert_eq!(hex(keys.as_flattened()), public);
        }
    }
    let account = account(REGTEST, "", 1);
    assert_eq!(account.public_keys(3, 2).expect("derives")[1], public_key(4));
    assert!(account.secret_key(1 << 31).is_none() && account.public_keys(u32::MAX, 2).is_none());
}

/// Older versions of Core let a phrase with a wrong checksum pass, and some wallets have one.
#[test]
fn a_phrase_with_a_wrong_checksum_has_keys() {
    const SEED: &str = "94cfb81f135f8d85d787a84173cf1e9fc51792f3723e2b93a162fa57a03370fd\
                        80971d026eed300544116dfee4d5b375c77ea86b65dfd44e2ecda58044684fe0";
    let phrase = ["abandon"; 12].join(" ");
    let keys = Keystore::empty(false, &params());
    assert!(keys.with_mnemonic(phrase.as_bytes(), b"", 128).is_none());
    let keys = keys.with_seed(&parse_hex(SEED).expect("is hex")).expect("a seed");
    let has_keys = |passphrase: &[u8]| {
        let secrets = HdSecrets {
            seed: SecretBytes::new(Vec::new()),
            mnemonic: SecretBytes::new(phrase.clone().into()),
            passphrase: SecretBytes::new(passphrase.to_vec()),
        };
        keys.operator_account(&secrets, 1).is_some()
    };
    assert!(has_keys(b""));
    assert!(!has_keys(b"another"));
}

/// Core cuts a long passphrase, and BIP39 does not: a wallet of either has the keys of its own seed.
#[test]
fn a_long_passphrase_has_the_keys_of_the_rule_that_made_the_wallet() {
    // As `import-mnemonic` stores it: normalised, and of 300 bytes.
    let long = "e\u{301}".repeat(100);
    let secrets = HdSecrets {
        seed: SecretBytes::new(Vec::new()),
        mnemonic: SecretBytes::new(REGTEST.into()),
        passphrase: SecretBytes::new(long.clone().into()),
    };
    let core = core_seed(REGTEST.as_bytes(), long.as_bytes());
    let bip39 = bip39_seed(REGTEST, &"é".repeat(100));
    assert_ne!(core, bip39);
    for seed in [core, bip39] {
        let keys = Keystore::empty(false, &params()).with_seed(&seed).expect("a seed");
        let account = keys.operator_account(&secrets, 1).expect("is its own");
        let secret = account.secret_key(2).expect("derives").as_bytes().to_vec();
        let public = account.public_keys(2, 1).expect("derives")[0].to_vec();
        assert!((secret, public) == operator_key(seed, 2));
    }
}

struct Rig {
    chain: Arc<FakeChain>,
    dir: TempDir,
    /// New wallets of this one have [`REGTEST`], and follow their keys from the start.
    given: Arc<WalletService>,
    /// Those of this one get a random phrase.
    random: Arc<WalletService>,
}

fn service(dir: &Path, chain: &Arc<FakeChain>, phrase: &str) -> Arc<WalletService> {
    let config = ServiceConfig {
        hd: HdDefaults {
            mnemonic: SecretBytes::new(phrase.into()),
            ..HdDefaults::default()
        },
        ..config(dir)
    };
    WalletService::new(config, chain.clone())
}

impl Rig {
    fn new() -> Rig {
        let dir = tempfile::tempdir().expect("a directory under TMPDIR");
        let chain = FakeChain::new();
        Rig {
            given: service(dir.path(), &chain, REGTEST),
            random: service(dir.path(), &chain, ""),
            chain,
            dir,
        }
    }

    fn wallet(&self, name: &str) -> Arc<dyn Wallet> {
        self.given.create(name, CreateOptions::default()).expect("creates").wallet
    }

    /// A wallet that was given the phrase and has no rows of operator keys yet.
    fn without_rows(&self, name: &str) -> Arc<dyn Wallet> {
        let wallet = self.wallet(name);
        assert!(with_ops(&*wallet, |ops| ops.ext_delete(TABLE, PUBKEYS)).expect("deletes"));
        assert!(!follows(&*wallet));
        wallet
    }
}

fn is_free(_: &[u8; 48]) -> bool {
    false
}

fn issue_with(
    wallet: &dyn Wallet,
    in_use: impl Fn(&[u8; 48]) -> bool,
) -> Result<(u32, String), WalletError> {
    wallet.sync_with_chain().expect("syncs");
    let issued = with_ops(wallet, |ops| ops.issue_operator_key(&mut |key| in_use(key)));
    issued.map(|(index, key)| (index, hex(key.as_bytes())))
}

fn issue(wallet: &dyn Wallet) -> u32 {
    issue_with(wallet, is_free).expect("issues").0
}

fn get(wallet: &dyn Wallet, index: u32) -> Result<String, WalletError> {
    with_ops(wallet, |ops| ops.operator_key(index)).map(|key| hex(key.as_bytes()))
}

/// Whether it has the rows of the next keys.
fn follows(wallet: &dyn Wallet) -> bool {
    with_ops(wallet, |ops| ops.ext_get(TABLE, PUBKEYS)).expect("reads").is_some()
}

fn counter(wallet: &dyn Wallet) -> Option<Vec<u8>> {
    wallet.sync_with_chain().expect("syncs");
    with_ops(wallet, |ops| ops.ext_get(TABLE, NEXT_INDEX)).expect("reads")
}

fn lock(wallet: &dyn Wallet) {
    wallet.encrypt(&passphrase()).expect("encrypts");
}

fn unlock(wallet: &dyn Wallet) {
    wallet.unlock(&passphrase(), 600, false).expect("unlocks");
}

fn passphrase() -> SecretBytes {
    SecretBytes::new(b"passphrase".to_vec())
}

fn not_issued(index: u32) -> WalletError {
    let text = format!("operator key {index} has not been issued by this wallet");
    WalletError::InvalidParameter(text)
}

fn unreadable() -> WalletError {
    WalletError::Wallet("Operator key records could not be read or written".into())
}

fn provider(tx_type: TxType, payload: Vec<u8>) -> TxRef {
    Arc::new(Tx::new(Transaction::new(3, tx_type, vec![], vec![], 0, payload)))
}

/// A ProUpRegTx that gives a masternode the operator key `key`, whose bytes are in the scheme of
/// `version`.
fn assigning(version: u16, key: [u8; 48]) -> TxRef {
    let mut payload = version.to_le_bytes().to_vec();
    payload.extend([0; 32 + 2]);
    payload.extend(key);
    payload.extend([0; 20]);
    payload.push(0);
    payload.extend([0; 32]);
    payload.push(0);
    let tx = provider(TxType::ProviderUpdateRegistrar, payload);
    assert!(tx.payload().expect("has one").expect("decodes").is_complete());
    tx
}

fn assigns(index: u32) -> TxRef {
    assigning(2, public_key(index))
}

/// The wallets with one phrase give out the same keys in the same order. What a masternode has is
/// passed over, with every key before it.
// Core: operator_keys_rederive_after_restore
#[test]
fn a_restored_wallet_gives_the_same_keys() {
    let rig = Rig::new();
    let first = rig.without_rows("first");
    assert_eq!(get(&*first, 0), Err(not_issued(0)));
    assert_eq!(issue_with(&*first, is_free), Ok((0, KEY_0.into())));
    assert_eq!(issue_with(&*first, is_free), Ok((1, KEY_1.into())));
    assert_eq!(get(&*first, 0), Ok(KEY_0.into()));
    assert_eq!(get(&*first, 2), Err(not_issued(2)));

    let second = rig.wallet("second");
    let has = |index| {
        let used = public_key(index);
        move |key: &[u8; 48]| *key == used
    };
    assert_eq!(issue_with(&*second, has(0)), Ok((1, KEY_1.into())));
    assert_eq!(get(&*second, 0), Ok(KEY_0.into()));
    assert_eq!(issue_with(&*second, has(5)).map(|(index, _)| index), Ok(6));
    assert!(get(&*second, 5).is_ok());

    // Also when that takes it past all it looked for.
    let fourth = rig.wallet("fourth");
    let used = [5, 1003].map(public_key);
    let next = issue_with(&*fourth, |key| used.contains(key));
    assert_eq!(next.map(|(index, _)| index), Ok(1004));

    // A row of public keys that cannot be read is derived again.
    let third = rig.wallet("third");
    with_ops(&*third, |ops| ops.ext_put(TABLE, PUBKEYS, &[0])).expect("writes");
    assert_eq!(issue_with(&*third, has(0)), Ok((1, KEY_1.into())));
}

/// Without a counter that can be read no key is given out.
#[test]
fn a_counter_that_cannot_be_read() {
    let rig = Rig::new();
    let wallet = rig.wallet("w");
    assert_eq!(issue(&*wallet), 0);
    with_ops(&*wallet, |ops| ops.ext_put(TABLE, NEXT_INDEX, &[1, 0, 0])).expect("writes");
    assert_eq!(issue_with(&*wallet, is_free), Err(unreadable()));
    assert_eq!(get(&*wallet, 0), Err(unreadable()));
}

/// A key that the caller does not get is given out the next time, and one that it got never again.
#[test]
fn a_key_is_given_out_once() {
    let rig = Rig::new();
    let wallet = rig.wallet("w");
    let undone = with_ops(&*wallet, |ops| {
        assert_eq!(ops.issue_operator_key(&mut is_free)?.0, 0);
        assert_eq!(ops.issue_operator_key(&mut is_free)?.0, 1);
        Err::<(), _>(WalletError::Misc("undone".into()))
    });
    assert!(undone.is_err());
    assert_eq!((counter(&*wallet), issue(&*wallet)), (None, 0));

    rig.given.unload(wallet, None).expect("unloads");
    let wallet = open_on(rig.dir.path(), "w", KEYPOOL, rig.chain.clone());
    assert_eq!((get(&*wallet, 0), issue(&*wallet)), (Ok(KEY_0.into()), 1));

    wallet.locked(|ops| ops.state.sql(|conn| conn.execute_batch("nonsense"))).expect_err("fails");
    assert_eq!(issue_with(&*wallet, is_free), Err(unreadable()));
}

// Core: operator_keys_need_unlocked_wallet
#[test]
fn a_locked_wallet_gives_no_key() {
    let rig = Rig::new();
    let wallet = rig.without_rows("w");
    assert_eq!(issue(&*wallet), 0);
    lock(&*wallet);
    let locked = (-13, "Error: Please enter the wallet passphrase with walletpassphrase first.");
    let locked = Err((locked.0, locked.1.to_owned()));
    let refuses = || {
        assert_eq!(get(&*wallet, 0).map_err(code_and_text), locked);
        let issued = issue_with(&*wallet, is_free).map(|(_, key)| key);
        assert_eq!(issued.map_err(code_and_text), locked);
    };
    refuses();
    wallet.unlock(&passphrase(), 600, true).expect("unlocks");
    refuses();
    unlock(&*wallet);
    assert_eq!((get(&*wallet, 0), issue(&*wallet)), (Ok(KEY_0.into()), 1));
}

/// A transaction that gives a masternode one of the next keys moves the counter past it, also while
/// the wallet is locked. The transaction is not the wallet's.
// Core: operator_key_counter_advances_from_synced_protx
#[test]
fn a_transaction_moves_the_counter() {
    let rig = Rig::new();
    let wallet = rig.wallet("w");
    lock(&*wallet);
    let tx = assigns(0);
    rig.chain.add_to_mempool(tx.clone());
    assert_eq!(counter(&*wallet), Some(vec![1, 0, 0, 0]));
    assert!(with_ops(&*wallet, |ops| Ok(ops.tx(&tx.txid()))).expect("reads").is_none());
    unlock(&*wallet);
    assert_eq!((get(&*wallet, 0), issue(&*wallet)), (Ok(KEY_0.into()), 1));

    // In a block, from a payload of the version before it, and never backwards.
    let mut legacy = public_key(4);
    legacy[0] = legacy[0] & 0x1f | (legacy[0] & 0x20) << 2;
    rig.chain.mine(vec![assigning(1, legacy), assigns(3)]);
    assert_eq!(counter(&*wallet), Some(vec![5, 0, 0, 0]));
    // The same bytes under the scheme that they are not in are another key, or none.
    rig.chain.mine(vec![assigning(2, legacy), assigning(1, public_key(6)), assigns(0)]);
    assert_eq!(counter(&*wallet), Some(vec![5, 0, 0, 0]));
    let mined = assigns(5);
    rig.chain.mine(vec![mined]);
    rig.chain.reorg(1, vec![vec![], vec![]]);
    assert_eq!(counter(&*wallet), Some(vec![6, 0, 0, 0]));

    // A payload with bytes after it does not count.
    let mut extra = assigns(8).extra_payload().to_vec();
    extra.push(0);
    rig.chain.mine(vec![provider(TxType::ProviderUpdateRegistrar, extra)]);
    assert_eq!((counter(&*wallet), issue(&*wallet)), (Some(vec![6, 0, 0, 0]), 6));
}

/// A counter at the end of its range, as only a file made for it has, stays there, and the wallet
/// goes on following the chain.
#[test]
fn a_counter_at_the_end_of_its_range_stays() {
    let rig = Rig::new();
    let wallet = rig.wallet("w");
    let put = |next: u32, keys: &[u8]| {
        with_ops(&*wallet, |ops| {
            ops.ext_put(TABLE, PUBKEYS, &[&next.to_le_bytes(), keys].concat())?;
            ops.ext_put(TABLE, NEXT_INDEX, &next.to_le_bytes())
        })
        .expect("writes");
    };
    put(u32::MAX, &public_key(3));
    rig.chain.add_to_mempool(assigns(3));
    assert_eq!(counter(&*wallet), Some(vec![0xff; 4]));
    rig.chain.mine(vec![assigns(3)]);
    assert_eq!(counter(&*wallet), Some(vec![0xff; 4]));

    put(7, &public_key(7));
    rig.chain.mine(vec![assigns(7)]);
    assert_eq!(counter(&*wallet), Some(vec![8, 0, 0, 0]));
}

/// One that a block's transaction pushes out of the mempool counts too, when the wallet did not look
/// for its keys yet as it came.
#[test]
fn a_transaction_that_leaves_the_mempool_moves_the_counter() {
    let rig = Rig::new();
    let wallet = rig.without_rows("w");
    let gone = assigns(7);
    rig.chain.add_to_mempool(gone.clone());
    assert_eq!((counter(&*wallet), issue(&*wallet)), (None, 0));
    rig.chain.remove_from_mempool(&gone.txid(), MempoolRemovalReason::Conflict);
    assert_eq!(counter(&*wallet), Some(vec![8, 0, 0, 0]));
}

/// An open wallet looks for the next 1000 keys after each that was used.
#[test]
fn an_open_wallet_goes_on_looking() {
    let rig = Rig::new();
    let wallet = rig.wallet("w");
    for index in [999, 1500] {
        rig.chain.add_to_mempool(assigns(index));
        assert_eq!(counter(&*wallet), Some((index + 1).to_le_bytes().to_vec()));
    }
}

/// A locked wallet knows the next 1000 keys only. The unlock adds those that are missing.
// Core: operator_key_counter_advances_from_synced_protx
#[test]
fn an_unlock_adds_the_missing_keys() {
    let rig = Rig::new();
    let wallet = rig.wallet("w");
    lock(&*wallet);
    let after = |index| {
        rig.chain.add_to_mempool(assigns(index));
        counter(&*wallet)
    };
    let nine = Some(1000u32.to_le_bytes().to_vec());
    assert_eq!((after(1000), after(999)), (None, nine.clone()));
    assert_eq!(after(1001), nine);
    // An unlock for mixing does not open the seed.
    wallet.unlock(&passphrase(), 600, true).expect("unlocks");
    assert_eq!(after(1002), nine);
    unlock(&*wallet);
    wallet.lock().expect("locks");
    assert_eq!(after(1003), Some(1004u32.to_le_bytes().to_vec()));
    unlock(&*wallet);
    assert_eq!(issue(&*wallet), 1004);

    // Not to a wallet that has never looked for any.
    let other = rig.without_rows("other");
    lock(&*other);
    unlock(&*other);
    assert!(!follows(&*other));
}

/// What a wallet with the phrase missed comes with a rescan. It reads every block then, since the
/// filters know nothing of operator keys.
#[test]
fn a_rescan_finds_the_used_keys() {
    let rig = Rig::new();
    rig.chain.index_filters(&[]);
    rig.chain.mine(vec![assigns(2)]);
    rig.chain.mine(vec![]);
    let wallet = rig.wallet("w");
    assert_eq!(counter(&*wallet), None);
    let scan = || {
        let reservation = wallet.reserve_rescan(false).expect("is free");
        let request = RescanRequest {
            start_height: 0,
            stop_height: None,
            update: true,
        };
        wallet.rescan(&*reservation, request).expect("scans");
        counter(&*wallet)
    };
    assert_eq!(scan(), Some(vec![3, 0, 0, 0]));
    // Without the public keys it is the fast scan again, which finds nothing.
    with_ops(&*wallet, |ops| {
        ops.ext_delete(TABLE, PUBKEYS)?;
        ops.ext_delete(TABLE, NEXT_INDEX)
    })
    .expect("deletes");
    assert_eq!(scan(), None);

    // So does a load of a wallet that was away.
    assert_eq!(issue(&*wallet), 0);
    rig.given.unload(wallet, None).expect("unloads");
    rig.chain.mine(vec![assigns(7)]);
    let wallet = rig.given.load("w", None).expect("loads").wallet;
    assert_eq!(issue(&*wallet), 8);
}

/// Also in a block from before the wallet's birth.
#[test]
fn an_old_block_moves_the_counter() {
    let rig = Rig::new();
    let start = rig.chain.now();
    rig.chain.set_time(start + 24 * 60 * 60);
    let wallet = rig.wallet("w");
    rig.chain.set_time(start);
    rig.chain.mine(vec![assigns(1)]);
    assert_eq!(issue(&*wallet), 2);
}

/// A phrase that was given may have been used by another wallet, and a random one not.
#[test]
fn a_wallet_follows_its_keys_once_a_phrase_was_given() {
    let rig = Rig::new();
    assert!(follows(&*rig.wallet("given")));
    let random = rig.random.create("random", CreateOptions::default()).expect("creates").wallet;
    assert!(!follows(&*random));
    assert_eq!(issue(&*random), 0);
    assert!(follows(&*random));
    // Core makes such a wallet with a random phrase (AD-WL2A-6), and so has nothing to look for.
    let options = CreateOptions {
        passphrase: Some(passphrase()),
        ..CreateOptions::default()
    };
    let encrypted = rig.given.create("encrypted", options).expect("creates").wallet;
    assert!(follows(&*encrypted));
    rig.chain.mine(vec![assigns(2)]);
    unlock(&*encrypted);
    assert_eq!(issue(&*encrypted), 3);

    let upgraded = |name: &str, phrase: Option<&str>| {
        let wallet = rig.random.create(name, blank()).expect("creates").wallet;
        let phrase = phrase.map(|phrase| SecretBytes::new(phrase.into()));
        with_ops(&*wallet, |ops| ops.upgrade_to_hd(phrase.as_ref(), None)).expect("upgrades");
        wallet
    };
    assert!(!follows(&*upgraded("new", None)));
    let restored = upgraded("restored", Some(REGTEST));
    assert!(follows(&*restored));
    assert_eq!(issue_with(&*restored, is_free), Ok((0, KEY_0.into())));
}

/// Which wallets have operator keys.
// Core: operator_keys in platform_key_source tests
#[test]
fn a_wallet_without_operator_keys() {
    let rig = Rig::new();
    let refusal = |wallet: &dyn Wallet| {
        code_and_text(issue_with(wallet, is_free).expect_err("has no operator keys"))
    };
    let unsupported =
        (-4, "Operator keys need a descriptor wallet with private keys and a mnemonic".to_owned());
    assert_eq!(refusal(&*create_legacy(&rig.given, "legacy")), unsupported);
    for (name, more) in [("blank", 0), ("watch", flags::DISABLE_PRIVATE_KEYS)] {
        let options = CreateOptions {
            disable_private_keys: more != 0,
            ..blank()
        };
        let wallet = rig.given.create(name, options).expect("creates").wallet;
        assert_eq!(refusal(&*wallet), unsupported);
    }

    // A pool from another master key, and then both.
    let wallet = rig.wallet("w");
    let other = rig.random.create("other", CreateOptions::default()).expect("creates").wallet;
    let mut pools = Vec::new();
    with_ops(&*other, |ops| {
        ops.descriptors(true, &mut |info, _| {
            if let Some(internal) = info.internal.filter(|_| !info.coinjoin) {
                pools.push((info.descriptor.clone(), internal));
            }
        })
    })
    .expect("lists");
    assert_eq!(pools.len(), 2);
    let import = |(descriptor, internal): &(String, bool)| {
        let import = DescriptorImport {
            descriptor: descriptor.clone(),
            active: true,
            internal: *internal,
            range: Some((0, 3)),
            next_index: Some(0),
            timestamp: Birth::Genesis,
            label: None,
        };
        with_ops(&*wallet, |ops| ops.import_descriptor(&import)).expect("imports");
    };
    assert_eq!(issue(&*wallet), 0);
    import(&pools[0]);
    // The next 1000 keys are not all there after the first one was given out.
    let ambiguous = "Active descriptors of this wallet come from different root keys";
    assert_eq!(refusal(&*wallet), (-4, ambiguous.into()));
    import(&pools[1]);
    assert_eq!(refusal(&*wallet), unsupported);
}
