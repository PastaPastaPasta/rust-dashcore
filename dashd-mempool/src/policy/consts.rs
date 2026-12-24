//! Constants from Dash Core v24.0.0 `policy/policy.h:23-83,95`.

use dash_consensus::script::ScriptFlags;
use dash_consensus::tx::locks::LockTimeFlags;

pub const DEFAULT_BLOCK_MAX_SIZE: u32 = 2_000_000;
pub const DEFAULT_BLOCK_MIN_TX_FEE: u32 = 1_000;
pub const MAX_STANDARD_TX_SIZE: u32 = 100_000;
pub const MIN_STANDARD_TX_SIZE: u32 = 65;
pub const MAX_P2SH_SIGOPS: u32 = 15;
pub const MAX_STANDARD_TX_SIGOPS: u32 = 4_000;
pub const DEFAULT_INCREMENTAL_RELAY_FEE: u32 = 1_000;
pub const DEFAULT_BYTES_PER_SIGOP: u32 = 20;
// Core: v24.1.0-rc.3 src/policy/policy.h:41
pub const DEFAULT_PERMIT_BAREMULTISIG: bool = false;
pub const MAX_STANDARD_SCRIPTSIG_SIZE: u32 = 1_650;
pub const DUST_RELAY_TX_FEE: u32 = 3_000;
pub const DEFAULT_MIN_RELAY_TX_FEE: u32 = 1_000;
/// v24.1.0rc3 src/policy/policy.h:53, from the block on that has `relay_fee`'s EHF signal.
pub const DEFAULT_SIGNALLED_MIN_RELAY_TX_FEE: u32 = 100_000;
/// v24.1.0rc3 src/policy/policy.h:63.
pub const DEFAULT_COIN_AGE_RELAY_TX_FEE: u32 = 1_000;
/// v24.1.0rc3 src/policy/policy.h:66.
pub const COIN_AGE_CREDIT_BLOCKS: i64 = 2_560_000;
/// v24.1.0rc3 src/policy/policy.h:68: `COIN / 1000`.
pub const COIN_AGE_FULL_OUTPUT_VALUE: i64 = 100_000;
/// v24.1.0rc3 src/policy/policy.h:70: `CoinJoin::GetCollateralAmount()`.
pub const COINJOIN_COLLATERAL_FEE: i64 = 10_000;
/// v24.1.0rc3 src/policy/policy.h:72: `CoinJoin::GetMaxCollateralAmount()`.
pub const MAX_COINJOIN_COLLATERAL_VALUE: i64 = 4 * COINJOIN_COLLATERAL_FEE;
/// v24.0.5 src/policy/policy.h:53.
pub const MEMPOOL_LOCK_FEE_START_BYTES: u64 = 24_000_000;
/// v24.0.5 src/policy/policy.h:55.
pub const MEMPOOL_LOCK_FEE_STEP_BYTES: u64 = 24_000_000;
/// v24.0.5 src/policy/policy.h:57.
pub const MEMPOOL_LOCK_FEE_MAX_DOUBLINGS: u64 = 10;
pub const DEFAULT_ANCESTOR_LIMIT: u32 = 25;
pub const DEFAULT_ANCESTOR_SIZE_LIMIT_KVB: u32 = 101;
pub const DEFAULT_DESCENDANT_LIMIT: u32 = 25;
pub const DEFAULT_DESCENDANT_SIZE_LIMIT_KVB: u32 = 101;
pub const EXTRA_DESCENDANT_TX_SIZE_LIMIT: u32 = 10_000;
pub const STANDARD_SCRIPT_VERIFY_FLAGS: ScriptFlags = ScriptFlags::STANDARD;
pub const STANDARD_NOT_MANDATORY_VERIFY_FLAGS: ScriptFlags =
    STANDARD_SCRIPT_VERIFY_FLAGS.difference(ScriptFlags::MANDATORY_V24_0);
pub const STANDARD_LOCKTIME_VERIFY_FLAGS: LockTimeFlags = LockTimeFlags::VERIFY_SEQUENCE;
pub const TX_MAX_STANDARD_VERSION: i16 = 3;
