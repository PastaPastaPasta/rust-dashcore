//! The finality floor, below which a truncation cannot undo the wallet's
//! blocks, and `rewind_to_birth`, the reset a rewind below it takes.

use dashcore::blockdata::script::ScriptBuf;
use dashcore::ephemerealdata::chain_lock::ChainLock;
use dashcore::ephemerealdata::instant_lock::InstantLock;
use dashcore::{BlockHash, OutPoint, Transaction, TxIn, TxOut, Txid};

use crate::account::{AccountType, ManagedAccountTrait};
use crate::test_utils::TestWalletContext;
use crate::transaction_checking::{BlockInfo, TransactionContext};
use crate::wallet::managed_wallet_info::managed_account_operations::ManagedAccountOperations;
use crate::wallet::managed_wallet_info::wallet_info_interface::WalletInfoInterface;
#[cfg(feature = "serde")]
use crate::wallet::ManagedWalletInfo;

const FUNDING_VALUE: u64 = 1_000_000;

fn in_block(height: u32) -> TransactionContext {
    TransactionContext::InBlock(block(height))
}

fn in_chain_locked_block(height: u32) -> TransactionContext {
    TransactionContext::InChainLockedBlock(block(height))
}

fn block(height: u32) -> BlockInfo {
    BlockInfo::new(height, BlockHash::from_byte_array([height as u8; 32]), 1_650_000_000 + height)
}

fn spend_to_external(funding: &Transaction) -> Transaction {
    Transaction {
        version: 2,
        lock_time: 0,
        input: vec![TxIn {
            previous_output: OutPoint::new(funding.txid(), 0),
            script_sig: ScriptBuf::new(),
            sequence: 0xffffffff,
            witness: dashcore::Witness::new(),
        }],
        output: vec![TxOut {
            value: FUNDING_VALUE - 1_000,
            script_pubkey: ScriptBuf::new_p2pkh(&dashcore::PubkeyHash::from_byte_array([0x77; 20])),
        }],
        special_transaction_payload: None,
    }
}

#[test]
fn a_new_wallet_starts_with_a_zero_floor() {
    let mut info = TestWalletContext::new_random().managed_wallet;
    assert_eq!(info.metadata.finality_floor, Some(0));

    info.update_synced_height(150);

    assert_eq!(info.finality_floor(), 0, "a checkpoint without a ChainLock makes nothing final");
}

#[test]
fn an_applied_chain_lock_raises_the_floor_and_a_lower_one_keeps_it() {
    let mut info = TestWalletContext::new_random().managed_wallet;

    info.apply_chain_lock(ChainLock::dummy(120));
    assert_eq!(info.finality_floor(), 120);

    info.apply_chain_lock(ChainLock::dummy(100));
    assert_eq!(info.finality_floor(), 120);
}

#[test]
fn a_noted_chain_lock_raises_the_floor_to_the_prune_boundary() {
    let mut info = TestWalletContext::new_random().managed_wallet;
    info.update_synced_height(150);

    info.note_chain_lock_height(200);
    assert_eq!(info.finality_floor(), 150, "the prune boundary is capped by synced_height");

    info.update_synced_height(250);
    assert_eq!(info.finality_floor(), 200, "and then by the noted lock");
    assert!(info.last_applied_chain_lock().is_none());
}

/// A spend first seen chain-locked is settled on the spot: the coins it spent
/// are forgotten, so the floor moves to its block.
#[tokio::test]
async fn a_chain_locked_spend_raises_the_floor_to_its_block() {
    let mut ctx = TestWalletContext::new_random();
    let funding = Transaction::dummy(&ctx.receive_address, 0..1, &[FUNDING_VALUE]);
    let spend = spend_to_external(&funding);
    assert!(ctx.check_transaction(&funding, in_block(100)).await.is_relevant);
    assert_eq!(ctx.managed_wallet.finality_floor(), 0);

    assert!(ctx.check_transaction(&spend, in_chain_locked_block(130)).await.is_relevant);

    assert_eq!(ctx.managed_wallet.finality_floor(), 130);
    assert!(ctx.managed_wallet.last_applied_chain_lock().is_none());
}

#[test]
fn a_conflict_sweep_with_a_chain_locked_winner_raises_the_floor() {
    let ctx = TestWalletContext::new_random();
    let winner =
        spend_to_external(&Transaction::dummy(&ctx.receive_address, 0..1, &[FUNDING_VALUE]));
    let mut info = ctx.managed_wallet;

    info.sweep_conflicts(&winner, &in_block(110));
    assert_eq!(info.finality_floor(), 0);

    info.sweep_conflicts(&winner, &in_chain_locked_block(110));
    assert_eq!(info.finality_floor(), 110);
}

/// A record without a floor refuses a reorg only below its applied ChainLock,
/// and counts `synced_height`, or a higher applied ChainLock, as its open
/// reset floor. A truncation stores the lock as the floor and the synced
/// height it inherited.
#[test]
fn a_record_without_a_floor_counts_its_synced_height() {
    let mut info = TestWalletContext::new_random().managed_wallet;
    info.metadata.finality_floor = None;
    info.metadata.synced_height = 150;
    info.metadata.last_processed_height = 150;
    assert_eq!(info.finality_floor(), 0);
    assert_eq!(info.open_reset_floor(), 150);

    info.metadata.last_applied_chain_lock = Some(ChainLock::dummy(170));
    assert_eq!(info.finality_floor(), 170);
    assert_eq!(info.open_reset_floor(), 170);
    info.metadata.last_applied_chain_lock = Some(ChainLock::dummy(130));
    assert_eq!(info.finality_floor(), 130);
    assert_eq!(info.open_reset_floor(), 150);

    assert_eq!(
        info.truncate_above(120).expect_err("refuses below the lock"),
        crate::Error::TruncateBelowChainLock {
            height: 120,
            chain_locked: 130,
        }
    );
    assert_eq!(info.synced_height(), 150);
    assert_eq!(info.metadata.finality_floor, None);
    assert_eq!(info.metadata.inherited_synced_height, None);

    info.truncate_above(140).expect("truncates below the synced height");
    assert_eq!(info.synced_height(), 140);
    assert_eq!(info.metadata.finality_floor, Some(130));
    assert_eq!(info.metadata.inherited_synced_height, Some(150));
    assert_eq!(info.finality_floor(), 130);
    assert_eq!(info.open_reset_floor(), 150);
}

/// A record without a floor stores both floors before a checkpoint moves, so
/// neither follows the checkpoint up: no finality step ran.
#[test]
fn a_record_without_a_floor_keeps_it_when_the_checkpoint_advances() {
    for checkpoint in [false, true] {
        let mut info = TestWalletContext::new_random().managed_wallet;
        info.metadata.finality_floor = None;
        info.metadata.synced_height = 150;
        info.metadata.last_processed_height = 150;

        if checkpoint {
            info.update_synced_checkpoint(200, vec![BlockHash::from_byte_array([200; 32])]);
        } else {
            info.update_synced_height(200);
        }

        assert_eq!(info.synced_height(), 200);
        assert_eq!(info.metadata.finality_floor, Some(0), "checkpoint form: {checkpoint}");
        assert_eq!(
            info.metadata.inherited_synced_height,
            Some(150),
            "checkpoint form: {checkpoint}"
        );
        assert_eq!(info.finality_floor(), 0);
        assert_eq!(info.open_reset_floor(), 150);
    }
}

/// An account added to a record without a floor stores both floors before the
/// checkpoint goes back to birth.
#[test]
fn a_record_without_a_floor_keeps_it_when_an_account_is_added() {
    let mut ctx = TestWalletContext::new_random();
    ctx.managed_wallet.metadata.finality_floor = None;
    ctx.managed_wallet.metadata.birth_height = 100;
    ctx.managed_wallet.metadata.synced_height = 150;

    ctx.managed_wallet
        .add_managed_account_from_xpub(
            AccountType::IdentityTopUp {
                registration_index: 7,
            },
            ctx.xpub,
        )
        .expect("adds the account");

    assert_eq!(ctx.managed_wallet.synced_height(), 99);
    assert_eq!(ctx.managed_wallet.metadata.finality_floor, Some(0));
    assert_eq!(ctx.managed_wallet.metadata.inherited_synced_height, Some(150));
    assert_eq!(ctx.managed_wallet.open_reset_floor(), 150);
}

/// A ChainLock applied to a record without a floor raises the refusal floor
/// to the lock and stores the synced height it inherited; the reset to birth
/// clears both.
#[test]
fn a_record_without_a_floor_keeps_its_synced_height_when_a_lock_raises_it() {
    let mut info = TestWalletContext::new_random().managed_wallet;
    info.metadata.finality_floor = None;
    info.metadata.synced_height = 150;
    info.metadata.last_processed_height = 150;

    info.apply_chain_lock(ChainLock::dummy(120));

    assert_eq!(info.metadata.finality_floor, Some(120));
    assert_eq!(info.metadata.inherited_synced_height, Some(150));
    assert_eq!(info.open_reset_floor(), 150);

    info.apply_chain_lock(ChainLock::dummy(160));
    assert_eq!((info.finality_floor(), info.open_reset_floor()), (160, 160));

    info.rewind_to_birth().expect("resets");
    assert_eq!(info.metadata.finality_floor, Some(0));
    assert_eq!(info.metadata.inherited_synced_height, None);
    assert_eq!(info.open_reset_floor(), 0);
}

/// Records written before the locator and the floors existed load with all
/// three at their defaults.
#[cfg(feature = "serde")]
#[test]
fn records_without_a_locator_or_floor_load_with_defaults() {
    let mut info = ManagedWalletInfo::dummy(2);
    info.update_synced_checkpoint(150, vec![BlockHash::from_byte_array([150; 32])]);
    info.metadata.finality_floor = Some(0);

    let mut json = serde_json::to_value(&info).expect("serialize");
    let metadata = json["metadata"].as_object_mut().expect("object");
    metadata.remove("synced_locator").expect("the locator");
    metadata.remove("finality_floor").expect("the floor");
    metadata.remove("inherited_synced_height").expect("the inherited synced height");
    let restored: ManagedWalletInfo = serde_json::from_value(json).expect("deserialize");

    assert!(restored.synced_locator().is_empty());
    assert_eq!(restored.metadata.finality_floor, None);
    assert_eq!(restored.metadata.inherited_synced_height, None);
    assert_eq!(restored.finality_floor(), 0);
    assert_eq!(restored.open_reset_floor(), 150);
}

/// The reset drops the mined state, finalized records and the ChainLock
/// included, and keeps accounts, address pools, spent-output claims and the
/// unmined records with their InstantSend locks. The funding block delivered
/// again credits the coin.
#[tokio::test]
async fn rewind_to_birth_drops_the_chain_state_and_keeps_the_accounts() {
    let mut ctx = TestWalletContext::new_random();
    ctx.managed_wallet.metadata.birth_height = 50;
    let funding = Transaction::dummy(&ctx.receive_address, 0..1, &[FUNDING_VALUE]);
    let spend = spend_to_external(&funding);
    let pending = Transaction::dummy(&ctx.receive_address, 5..6, &[FUNDING_VALUE / 2]);
    assert!(ctx.check_transaction(&funding, in_block(100)).await.is_relevant);
    assert!(ctx.check_transaction(&spend, in_block(105)).await.is_relevant);
    assert!(ctx.check_transaction(&pending, TransactionContext::Mempool).await.is_relevant);
    let lock = InstantLock {
        txid: pending.txid(),
        ..InstantLock::default()
    };
    assert!(ctx.managed_wallet.mark_instant_send_utxos(&pending.txid(), &lock));
    ctx.managed_wallet.update_last_processed_height(105);
    ctx.managed_wallet.update_synced_checkpoint(105, vec![BlockHash::from_byte_array([105; 32])]);
    ctx.managed_wallet.apply_chain_lock(ChainLock::dummy(105));
    let claim = OutPoint::new(Txid::from_byte_array([0x42; 32]), 0);
    ctx.managed_wallet.restore_spent_outpoints(&[(claim, None)]);
    let addresses = ctx.managed_wallet.monitored_addresses();
    assert_eq!(ctx.managed_wallet.finality_floor(), 105);
    let pending_context = ctx.transaction(&pending.txid()).context.clone();

    let truncation = ctx.managed_wallet.rewind_to_birth().expect("resets");

    let mut dropped = vec![funding.txid(), spend.txid()];
    dropped.sort_unstable();
    assert_eq!(truncation.txids, dropped);
    assert!(truncation.unconfirmed_txids.is_empty(), "the pending record kept its context");
    assert!(truncation.restored_outpoints.is_empty());

    let info = &ctx.managed_wallet;
    assert_eq!(info.synced_height(), 49);
    assert_eq!(info.last_processed_height(), 49);
    assert!(info.last_applied_chain_lock().is_none());
    assert!(info.synced_locator().is_empty());
    assert_eq!(info.metadata.finality_floor, Some(0));
    assert!(info.noted_chain_lock_height.is_none());
    assert!(info.observed_spent_outpoints().is_empty());
    assert_eq!(info.instant_send_locks().iter().collect::<Vec<_>>(), vec![&pending.txid()]);
    let history: Vec<Txid> = info.transaction_history().iter().map(|record| record.txid).collect();
    assert_eq!(history, vec![pending.txid()]);
    let utxos: Vec<OutPoint> = info.utxos().iter().map(|utxo| utxo.outpoint).collect();
    assert_eq!(utxos, vec![OutPoint::new(pending.txid(), 0)]);
    assert_eq!(info.balance().total(), FUNDING_VALUE / 2);
    let account = ctx.bip44_account();
    assert!(!account.has_transaction(&funding.txid()), "finalized txids are dropped too");
    assert!(!account.has_transaction(&spend.txid()));
    assert_eq!(ctx.transaction(&pending.txid()).context, pending_context);
    assert!(account.unsettled_spends().is_empty());
    assert!(account.spent_before_funded.is_empty());
    assert!(info.spent_claims.contains_key(&claim), "claims stay");
    assert_eq!(info.monitored_addresses(), addresses, "address pools stay");

    assert!(ctx.check_transaction(&funding, in_block(100)).await.is_relevant);
    assert_eq!(ctx.managed_wallet.balance().total(), FUNDING_VALUE + FUNDING_VALUE / 2);
}

/// The wallet's own unconfirmed send survives the reset: its record stays
/// unconfirmed and its input stays spent, so the funding block delivered again
/// does not make the coin spendable. The funding, chain-locked and so
/// finalized, is dropped.
#[tokio::test]
async fn rewind_to_birth_keeps_a_pending_send_and_its_spent_input() {
    let mut ctx = TestWalletContext::new_random();
    ctx.managed_wallet.metadata.birth_height = 50;
    let funding = Transaction::dummy(&ctx.receive_address, 0..1, &[FUNDING_VALUE]);
    let send = spend_to_external(&funding);
    let coin = OutPoint::new(funding.txid(), 0);
    assert!(ctx.check_transaction(&funding, in_block(100)).await.is_relevant);
    ctx.managed_wallet.update_last_processed_height(105);
    ctx.managed_wallet.apply_chain_lock(ChainLock::dummy(100));
    assert!(ctx.check_transaction(&send, TransactionContext::Mempool).await.is_relevant);
    assert_eq!(ctx.managed_wallet.balance().spendable(), 0);
    assert_eq!(ctx.managed_wallet.finality_floor(), 100);

    let truncation = ctx.managed_wallet.rewind_to_birth().expect("resets");

    assert_eq!(truncation.txids, vec![funding.txid()]);
    assert!(truncation.unconfirmed_txids.is_empty());
    assert!(truncation.restored_outpoints.is_empty());
    assert_eq!(ctx.transaction(&send.txid()).context, TransactionContext::Mempool);
    assert!(ctx.bip44_account().is_outpoint_spent(&coin), "the send's input stays spent");
    assert!(ctx.managed_wallet.utxos().is_empty());

    assert!(ctx.check_transaction(&funding, in_block(100)).await.is_relevant);

    let info = &ctx.managed_wallet;
    assert!(info.utxos().iter().all(|utxo| utxo.outpoint != coin), "the coin stays spent");
    assert_eq!(info.balance().spendable(), 0);
    assert_eq!(info.balance().total(), 0);
    assert_eq!(ctx.transaction(&send.txid()).context, TransactionContext::Mempool);
}

/// An InstantSend-locked record from a block the reset drops is kept as
/// unconfirmed, with its lock and its InstantSend-locked output.
#[tokio::test]
async fn rewind_to_birth_keeps_a_mined_instant_locked_record_as_unconfirmed() {
    let mut ctx = TestWalletContext::new_random();
    ctx.managed_wallet.metadata.birth_height = 50;
    let received = Transaction::dummy(&ctx.receive_address, 7..8, &[FUNDING_VALUE]);
    let lock = InstantLock {
        txid: received.txid(),
        ..InstantLock::default()
    };
    assert!(
        ctx.check_transaction(&received, TransactionContext::InstantSend(lock)).await.is_relevant
    );
    assert!(ctx.check_transaction(&received, in_block(100)).await.is_relevant);
    assert_eq!(ctx.transaction(&received.txid()).context, in_block(100));
    ctx.managed_wallet.update_last_processed_height(110);
    ctx.managed_wallet.metadata.finality_floor = Some(110);

    let truncation = ctx.managed_wallet.rewind_to_birth().expect("resets");

    assert!(truncation.txids.is_empty());
    assert_eq!(truncation.unconfirmed_txids, vec![received.txid()]);
    assert_eq!(ctx.transaction(&received.txid()).context, TransactionContext::Mempool);
    let info = &ctx.managed_wallet;
    assert!(info.instant_send_locks().contains(&received.txid()), "the lock stays");
    let utxos: Vec<_> = info.utxos().into_iter().collect();
    assert_eq!(utxos.len(), 1);
    assert_eq!(utxos[0].outpoint, OutPoint::new(received.txid(), 0));
    assert!(utxos[0].is_instantlocked);
    assert_eq!(info.balance().total(), FUNDING_VALUE);
}

/// The reset also drops outputs kept aside for a spent-output claim when their
/// funding record goes, mined or finalized: the rescan keeps them aside again.
#[tokio::test]
async fn rewind_to_birth_drops_the_outputs_kept_for_claims() {
    let mut ctx = TestWalletContext::new_random();
    let mined = Transaction::dummy(&ctx.receive_address, 0..1, &[FUNDING_VALUE]);
    let finalized = Transaction::dummy(&ctx.receive_address, 1..2, &[FUNDING_VALUE]);
    let claims = [OutPoint::new(mined.txid(), 0), OutPoint::new(finalized.txid(), 0)];
    ctx.managed_wallet.restore_spent_outpoints(&claims.map(|claimed| (claimed, None)));
    assert!(ctx.check_transaction(&mined, in_block(100)).await.is_relevant);
    assert!(ctx.check_transaction(&finalized, in_chain_locked_block(101)).await.is_relevant);
    for claimed in &claims {
        assert!(ctx.bip44_account().claim_guarded_outputs.contains_key(claimed));
    }

    ctx.managed_wallet.rewind_to_birth().expect("resets");

    assert!(ctx.bip44_account().claim_guarded_outputs.is_empty());
    for claimed in &claims {
        assert!(ctx.managed_wallet.spent_claims.contains_key(claimed), "the claim stays");
    }
}
