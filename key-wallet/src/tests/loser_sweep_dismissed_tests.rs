//! A conflict sweep credits again a coin only the removed loser spent, as it
//! was, and once; a coin the winner spends, or another recorded spend
//! still takes, stays spent.

use dashcore::blockdata::script::ScriptBuf;
use dashcore::ephemerealdata::instant_lock::InstantLock;
use dashcore::{Address, BlockHash, OutPoint, Transaction, TxIn, TxOut};

use crate::managed_account::managed_account_trait::ManagedAccountTrait;
use crate::test_utils::TestWalletContext;
use crate::transaction_checking::{BlockInfo, TransactionContext};

const A: u64 = 500_000;
const B: u64 = 400_000;

fn block_info(height: u32) -> BlockInfo {
    BlockInfo::new(height, BlockHash::from_byte_array([height as u8; 32]), 1_650_000_000 + height)
}

fn elsewhere() -> ScriptBuf {
    Address::p2pkh(
        &dashcore::PublicKey::from_slice(&[0x02; 33]).expect("pubkey"),
        dashcore::Network::Testnet,
    )
    .script_pubkey()
}

fn spend(inputs: &[OutPoint], value: u64) -> Transaction {
    Transaction {
        version: 2,
        lock_time: value as u32,
        input: inputs
            .iter()
            .map(|previous_output| TxIn {
                previous_output: *previous_output,
                ..Default::default()
            })
            .collect(),
        output: vec![TxOut {
            value,
            script_pubkey: elsewhere(),
        }],
        special_transaction_payload: None,
    }
}

/// A wallet whose receive address a mined funding transaction pays twice,
/// A and B, and that funding.
async fn funded() -> (TestWalletContext, Transaction, OutPoint, OutPoint) {
    let mut ctx = TestWalletContext::new_random();
    let funding = Transaction::dummy(&ctx.receive_address, 0..2, &[A, B]);
    ctx.check_transaction(&funding, TransactionContext::InBlock(block_info(100))).await;
    assert_eq!(ctx.managed_wallet.balance.confirmed(), A + B);
    let (a, b) = (OutPoint::new(funding.txid(), 0), OutPoint::new(funding.txid(), 1));
    (ctx, funding, a, b)
}

#[tokio::test]
async fn a_locked_loser_beaten_by_a_chain_locked_winner_gives_back_only_its_other_coin() {
    let (mut ctx, funding, a, b) = funded().await;
    let loser = spend(&[a, b], A + B - 1_000);
    let lock = InstantLock {
        txid: loser.txid(),
        inputs: vec![a, b],
        ..InstantLock::default()
    };
    ctx.check_transaction(&loser, TransactionContext::InstantSend(lock)).await;
    assert_eq!(ctx.managed_wallet.balance.total(), 0);

    let winner = spend(&[a], A - 1_000);
    let result = ctx
        .check_transaction(&winner, TransactionContext::InChainLockedBlock(block_info(101)))
        .await;
    assert_eq!(result.swept_transactions, vec![loser.txid()]);
    assert_eq!(result.released_outpoints, vec![b]);
    let account = ctx.bip44_account();
    assert!(!account.utxos.contains_key(&a), "the winner spends A");
    let restored = account.utxos.get(&b).expect("only the loser spent B");
    assert!(restored.is_confirmed);
    assert_eq!(restored.txout.value, B);
    assert_eq!(ctx.managed_wallet.balance.total(), B);

    ctx.check_transaction(&funding, TransactionContext::InBlock(block_info(100))).await;
    assert!(!ctx.bip44_account().utxos.contains_key(&a), "a rescan does not bring A back");
    assert_eq!(ctx.managed_wallet.balance.total(), B, "B is counted once");
}

/// L, abandoned, spends A and B, and another device's E spends B. L comes back locked, beating E,
/// then a ChainLocked W beats L on A: B is reported released although E spends it, until E is
/// mined. A known gap.
#[tokio::test]
async fn known_gap_a_coin_another_device_spent_shows_again_when_the_abandoned_payment_loses() {
    let (mut ctx, funding, a, b) = funded().await;
    let loser = ctx.signed(spend(&[a, b], A + B - 1_000), &[&funding]).await;
    ctx.check_transaction(&loser, TransactionContext::Mempool).await;
    ctx.managed_wallet.abandon_transaction(loser.txid());
    ctx.check_transaction(&funding, TransactionContext::InBlock(block_info(100))).await;
    assert_eq!(ctx.managed_wallet.balance.total(), A + B, "the abandon frees A and B");
    let other_device = ctx.signed(spend(&[b], B - 1_000), &[&funding]).await;
    ctx.check_transaction(&other_device, TransactionContext::Mempool).await;
    assert!(!ctx.bip44_account().utxos.contains_key(&b), "E spends B");

    let lock = InstantLock {
        txid: loser.txid(),
        inputs: vec![a, b],
        ..InstantLock::default()
    };
    ctx.check_transaction(&loser, TransactionContext::InstantSend(lock)).await;
    assert!(!ctx.bip44_account().transactions().contains_key(&other_device.txid()));
    let winner = spend(&[a], A - 1_000);
    let result = ctx
        .check_transaction(&winner, TransactionContext::InChainLockedBlock(block_info(101)))
        .await;
    assert_eq!(result.swept_transactions, vec![loser.txid()]);
    assert_eq!(result.released_outpoints, vec![b], "known gap: B is handed back while E spends it");
    assert!(
        !ctx.bip44_account().utxos.contains_key(&b),
        "L took B as no coin, so none is credited"
    );

    ctx.check_transaction(&other_device, TransactionContext::InBlock(block_info(102))).await;
    assert!(!ctx.bip44_account().utxos.contains_key(&b), "E is in a block");
    assert_eq!(ctx.managed_wallet.balance.total(), 0);
}
