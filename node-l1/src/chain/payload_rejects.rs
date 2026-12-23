//! Block-level cases for Core's context-free ProTx and asset-lock payload rejects (O10-7b and
//! O10-7c, PLAN M5 exit 4). Each [`Case`] is a block on an evo cut's tip that carries one special
//! transaction broken in one way. The node and Core get the same block and must refuse it alike:
//! the same reply, records (the reject's class among them), events and state, with the chain left
//! as it was.
//!
//! - [`CASES`] is the table: one row per defect, its transaction built by its [`Builder`]'s
//!   function with the defect as the one edit.
//! - [`Session::control`] runs a builder's unbroken transactions, one of each shape its cases
//!   break, so that a case's reject comes from its edit: both sides take it as a proposal or, for
//!   the updates that need a shared masternode, refuse it for that reason, which Core checks after
//!   every payload check.
//! - No fuzz target decodes this table: it is not in `EVO_BANK` and adds no op to an encoding.
//!
//! `census/payload-rejects.json` lists the cases for `l3-census.py`; `examples/chain_rejects.rs`
//! runs them for its claims.

use std::collections::BTreeSet;
use std::sync::Arc;

use dash_consensus::block::asset_unlocks_merkle_root;
use dash_consensus::hash::sha256d;
use dash_consensus::primitives::decode_block;
use dash_dml::specialtx::covenant::SHARED_COLLATERAL_SCRIPT;
use dash_dml::specialtx::sig::{SignedPayload, payload_sig_hash};
use dash_evo::spork::sign_compact;
use dash_oracle_sys::{ChainOp, Pin, Post};
use dash_pkc::bls::{BlsEagerSig, BlsLazyPk, BlsSchemeKind, BlsSchemeSource};
use dash_primitives::{
    AddrV1, AddrV2, CollateralShare, InputsHash, JoinSig, NIEntry, NIPurpose, NetInfo, NetInfoV1,
    NetInfoV2, PayoutShare, PlatformNodeId, RevocationReason, ServiceV1, ServiceV2, TxHash, TxType,
};
use dash_statedigest::{Kind, Record, Value as SdValue};
use dash_types::Numeric as _;
use dash_types::codec::BaseCodec;
use serde_json::{Value, json};

use super::build::{BlockPlan, Lock, OP_1, REGTEST_BITS, SPACING, TxPlan, VERSION_BITS_TOP};
use super::census::Census;
use super::core::{CoreSut, Schedule};
use super::credit;
use super::diff::{Judgement, judge};
use super::evo::{self, EvoAt, keys};
use super::evo_image::{EvoImage, LoadError, load_cut, rpc_hash_hex};
use super::generate::due_commitments;
use super::node::NodeSide;
use super::protx::ops::{Body, UNKNOWN, hash_of};
use super::protx::{
    self, Payload, REGULAR_COLLATERAL, bls_sig, inputs_hash_of, legacy_key, net_info, operator_key,
    p2pkh, payout, plain, platform_ports, pro_tx_version, rev_payload, serv_payload, session,
    special_tx, version_at,
};
use super::step::{ReplyClass, Step};
use super::world::World;
use crate::protx_mirror::{
    ProDisTx, ProRegTx, ProUpRegTx, ProUpRevTx, ProUpServTx, ProUpShareTx, ProUpSharedRegTx, ToBsdk,
};

#[cfg(test)]
mod tests;

const COIN: i64 = 100_000_000;
const MAX_MONEY: i64 = 21_000_000 * COIN;
/// Mainnet's P2P port, which no other network's masternode may use.
const MAINNET_PORT: u16 = 9_999;
/// `CProRegTx::MAX_EARLY_PERIOD_BLOCKS`.
const MAX_EARLY_PERIOD: u32 = 420_480;
/// `CPubKey::COMPACT_SIGNATURE_SIZE`.
const COMPACT_SIG: usize = 65;

/// What a case's transaction is built from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Builder {
    /// A ProRegTx with an internal collateral.
    Reg,
    /// A shared ProRegTx: two shares, both owners' consent, the template collateral.
    SharedReg,
    /// A ProUpServTx of an image masternode, signed by its operator key.
    UpServ,
    /// A ProUpRegTx of an image masternode, signed by its owner key.
    UpReg,
    /// A ProUpRevTx of an image masternode, signed by its operator key.
    UpRev,
    /// A ProDisTx naming an image masternode.
    Dis,
    /// A ProUpShareTx naming an image masternode.
    UpShare,
    /// A ProUpSharedRegTx naming an image masternode.
    UpSharedReg,
    /// An asset lock of three credits.
    Lock,
    /// An asset unlock signed by the platform quorum.
    Unlock,
}

impl Builder {
    pub const ALL: [Builder; 10] = [
        Builder::Reg,
        Builder::SharedReg,
        Builder::UpServ,
        Builder::UpReg,
        Builder::UpRev,
        Builder::Dis,
        Builder::UpShare,
        Builder::UpSharedReg,
        Builder::Lock,
        Builder::Unlock,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Builder::Reg => "reg",
            Builder::SharedReg => "shared_reg",
            Builder::UpServ => "upserv",
            Builder::UpReg => "upreg",
            Builder::UpRev => "uprev",
            Builder::Dis => "dis",
            Builder::UpShare => "upshare",
            Builder::UpSharedReg => "upsharedreg",
            Builder::Lock => "lock",
            Builder::Unlock => "unlock",
        }
    }

    /// The builders whose controls run on `schedule`'s cut. Before V24 the three updates of a shared
    /// masternode are refused for the era alone, and the rest have no case.
    pub fn controls(schedule: Schedule) -> &'static [Builder] {
        if schedule.v24_edge() {
            &[Builder::Unlock]
        } else {
            &Builder::ALL
        }
    }

    /// The builder's transactions with no defect, by shape, each with the reject both sides give it
    /// on an image without a shared masternode (`None`: they accept it), under V24 or before.
    fn shapes(self, v24: bool) -> &'static [Shape] {
        match self {
            Builder::Reg => &[
                ("regular", |cx| reg(cx, false, |_, _| {}), None),
                ("evo", |cx| reg(cx, true, |_, _| {}), None),
                ("regular, version 2", |cx| reg(cx, false, |p, n| legacy(p, n, 2)), None),
                ("evo, version 2", |cx| reg(cx, true, |p, n| legacy(p, n, 2)), None),
            ],
            Builder::SharedReg => &[("regular", |cx| shared(cx, |_, _| {}), None)],
            Builder::UpServ => &[("regular", |cx| upserv(cx, |_| {}, plain), None)],
            Builder::UpReg => &[("regular", |cx| upreg(cx, |_| {}), None)],
            Builder::UpRev => &[("regular", |cx| uprev(cx, |_| {}, plain), None)],
            Builder::Dis => &[("regular", |cx| dis(cx, |_| {}), Some("bad-prodis-not-shared"))],
            Builder::UpShare => {
                &[("regular", |cx| upshare(cx, |_| {}), Some("bad-proupshare-not-shared"))]
            }
            Builder::UpSharedReg => {
                &[("regular", |cx| upsharedreg(cx, |_| {}), Some("bad-proupsharedreg-not-shared"))]
            }
            Builder::Lock => &[("three credits", |cx| lock(cx, |_| {}, |_| {}), None)],
            Builder::Unlock if v24 => &[("version 2", |cx| unlock(cx, credit::UNLOCK_V2), None)],
            Builder::Unlock => &[("version 1", |cx| unlock(cx, credit::UNLOCK_V1), None)],
        }
    }
}

type Build = fn(&mut Cx<'_>) -> Result<TxPlan, String>;

/// An unbroken transaction: its name, its build and the reject it gets, if any.
type Shape = (&'static str, Build, Option<&'static str>);

/// The class of every reject in the table, as the `R` record names it.
const CLASS: &str = "consensus";

/// One defect: the transaction that has it and the Core reject it reaches.
pub struct Case {
    pub name: &'static str,
    pub builder: Builder,
    /// The cut it runs on: S3 under V24, S5 before it.
    pub schedule: Schedule,
    /// The census occurrence of its reject, `<file>:<function>#<ordinal>:<reason>`, the ordinal
    /// counting the function's literal rejects in source order.
    pub occurrence: &'static str,
    build: Build,
}

impl Case {
    /// The reject both sides give.
    pub fn reason(&self) -> &'static str {
        self.occurrence.rsplit(':').next().unwrap_or(self.occurrence)
    }
}

macro_rules! cases {
    ($($builder:ident $schedule:ident { $($name:literal $occurrence:literal $build:expr;)* })*) => {
        /// Every case.
        pub const CASES: &[Case] = &[$($(Case {
            name: $name,
            builder: Builder::$builder,
            schedule: Schedule::$schedule,
            occurrence: $occurrence,
            build: $build,
        },)*)*];
    };
}

cases! {
    Reg S3 {
        "reg_version_zero" "providertx.cpp:CProRegTx::IsTriviallyValid#1:bad-protx-version"
            |cx| reg_as(cx, |_, _| {}, |_| vec![0, 0]);
        "reg_evo_legacy_version" "providertx.cpp:CProRegTx::IsTriviallyValid#2:bad-protx-evo-version"
            |cx| reg(cx, true, |p, n| legacy(p, n, 1));
        "reg_type" "providertx.cpp:CProRegTx::IsTriviallyValid#3:bad-protx-type"
            |cx| reg_as(cx, |_, _| {}, unknown_type);
        "reg_mode" "providertx.cpp:CProRegTx::IsTriviallyValid#4:bad-protx-mode"
            |cx| reg(cx, false, |p, _| p.mode = 1);
        "reg_early_period_unshared" "providertx.cpp:CProRegTx::IsTriviallyValid#8:bad-protx-shares-empty-fields"
            |cx| reg(cx, false, |p, _| p.early_period_blocks = 1);
        "reg_early_penalty_unshared" "providertx.cpp:CProRegTx::IsTriviallyValid#8:bad-protx-shares-empty-fields"
            |cx| reg(cx, false, |p, _| p.early_penalty = 1);
        "reg_owner_null" "providertx.cpp:CProRegTx::IsTriviallyValid#9:bad-protx-key-null"
            |cx| reg(cx, false, |p, _| p.key_id_owner = [0; 20].into());
        "reg_operator_null" "providertx.cpp:CProRegTx::IsTriviallyValid#10:bad-protx-key-null"
            |cx| reg(cx, false, |p, _| p.pub_key_operator = null_key());
        "reg_voting_null" "providertx.cpp:CProRegTx::IsTriviallyValid#10:bad-protx-key-null"
            |cx| reg(cx, false, |p, _| p.key_id_voting = [0; 20].into());
        "reg_payouts_none" "providertx.cpp:IsPayoutListTriviallyValid#1:bad-protx-payouts-count"
            |cx| reg(cx, false, |p, _| p.payouts = Vec::new());
        "reg_payouts_nine" "providertx.cpp:IsPayoutListTriviallyValid#1:bad-protx-payouts-count"
            |cx| reg(cx, false, |p, _| p.payouts = split(&[2_000, 1_000, 1_000, 1_000, 1_000, 1_000, 1_000, 1_000, 1_000]));
        "reg_payout_below_min" "providertx.cpp:IsPayoutListTriviallyValid#2:bad-protx-payout-reward"
            |cx| reg(cx, false, |p, _| p.payouts = split(&[99, 9_901]));
        "reg_payout_above_max" "providertx.cpp:IsPayoutListTriviallyValid#2:bad-protx-payout-reward"
            |cx| reg(cx, false, |p, _| p.payouts = split(&[10_001]));
        "reg_payee_script" "providertx.cpp:IsPayoutListTriviallyValid#3:bad-protx-payee"
            |cx| reg(cx, false, |p, _| p.payouts = vec![PayoutShare::new(vec![OP_1].into(), 10_000)]);
        "reg_payee_twice" "providertx.cpp:IsPayoutListTriviallyValid#4:bad-protx-payee-dup"
            |cx| reg(cx, false, |p, _| p.payouts = vec![PayoutShare::new(payout().into(), 5_000); 2]);
        "reg_payout_sum" "providertx.cpp:IsPayoutListTriviallyValid#7:bad-protx-payout-reward-sum"
            |cx| reg(cx, false, |p, _| p.payouts = split(&[5_000, 4_999]));
        "reg_netinfo_no_core" "providertx.cpp:IsNetInfoTriviallyValid#1:bad-protx-netinfo-empty"
            |cx| reg(cx, true, |p, _| entries(p, |e| { e.remove(0); }));
        "reg_netinfo_platform_on_regular" "providertx.cpp:IsNetInfoTriviallyValid#2:bad-protx-netinfo-bad"
            |cx| reg(cx, false, |p, n| p.net_info = net_info(n, 3, true, false));
        "reg_netinfo_evo_no_https" "providertx.cpp:IsNetInfoTriviallyValid#3:bad-protx-netinfo-empty"
            |cx| reg(cx, true, |p, _| entries(p, |e| { e.pop(); }));
        "reg_netinfo_evo_no_p2p" "providertx.cpp:IsNetInfoTriviallyValid#3:bad-protx-netinfo-empty"
            |cx| reg(cx, true, |p, _| entries(p, |e| { e.remove(1); }));
        "reg_netinfo_port_zero" "providertx.cpp:CheckNetInfo#2:bad-protx-netinfo-port"
            |cx| reg(cx, false, |p, _| entries(p, |e| e[0].1 = vec![ipv4(1, 0)]));
        "reg_netinfo_v2_mainnet_port" "providertx.cpp:CheckNetInfo#2:bad-protx-netinfo-port"
            |cx| reg(cx, false, |p, n| { legacy(p, n, 2); p.net_info = service_v1(V4_LOOPBACK, MAINNET_PORT); });
        "reg_netinfo_v2_ipv6" "providertx.cpp:CheckNetInfo#3:bad-protx-netinfo-addr-type"
            |cx| reg(cx, false, |p, n| { legacy(p, n, 2); p.net_info = service_v1(V6_LOOPBACK, 21_000); });
        "reg_netinfo_invalid_entry" "providertx.cpp:CheckNetInfo#5:bad-protx-netinfo-bad"
            |cx| reg(cx, false, |p, _| entries(p, |e| e[0].1.push(NIEntry::Invalid)));
        "reg_netinfo_empty_purpose" "providertx.cpp:CheckNetInfo#5:bad-protx-netinfo-bad"
            |cx| reg(cx, false, |p, _| entries(p, |e| e.push((NIPurpose::PlatformP2p, Vec::new()))));
        "reg_netinfo_entry_twice" "providertx.cpp:CheckNetInfo#7:bad-protx-dup-netinfo-entry"
            |cx| reg(cx, false, |p, _| entries(p, |e| { let twin = e[0].1[0].clone(); e[0].1.push(twin); }));
        "reg_netinfo_address_twice" "providertx.cpp:CheckNetInfo#7:bad-protx-dup-netinfo-entry"
            |cx| reg(cx, false, |p, _| entries(p, |e| e[0].1 = vec![ipv4(2, 21_000), ipv4(2, 21_001)]));
        "reg_netinfo_five_entries" "providertx.cpp:CheckNetInfo#8:bad-protx-netinfo-maxlimit"
            |cx| reg(cx, false, |p, _| entries(p, |e| e[0].1 = (2..7).map(|host| ipv4(host, 21_000)).collect()));
        "reg_ipv6_core_primary" "providertx.cpp:CheckIPv4Primaries#1:bad-protx-netinfo-addr-type"
            |cx| reg(cx, false, |p, _| entries(p, |e| e[0].1 = vec![ipv6(21_000)]));
        "reg_domain_platform_primary" "providertx.cpp:CheckIPv4Primaries#2:bad-protx-netinfo-addr-type"
            |cx| reg(cx, true, |p, _| entries(p, |e| e[2].1 = vec![domain()]));
        "reg_platform_primary_elsewhere" "providertx.cpp:CheckIPv4Primaries#3:bad-protx-netinfo-addr"
            |cx| reg(cx, true, |p, _| entries(p, |e| e[1].1 = vec![ipv4(2, 22_000)]));
        "reg_platform_nodeid_null" "providertx.cpp:CheckProviderNetworkFields#3:bad-protx-platform-nodeid"
            |cx| reg(cx, true, |p, _| p.platform_node_id = Some(PlatformNodeId::from([0; 20])));
        "reg_v2_platform_p2p_mainnet_port" "providertx.cpp:CheckProviderNetworkFields#8:bad-protx-platform-p2p-port"
            |cx| reg(cx, true, |p, n| { legacy(p, n, 2); p.platform_p2p_port = Some(MAINNET_PORT); });
        "reg_v2_platform_http_mainnet_port" "providertx.cpp:CheckProviderNetworkFields#9:bad-protx-platform-http-port"
            |cx| reg(cx, true, |p, n| { legacy(p, n, 2); p.platform_http_port = Some(MAINNET_PORT); });
        "reg_v2_platform_ports_equal" "providertx.cpp:CheckProviderNetworkFields#10:bad-protx-platform-dup-ports"
            |cx| reg(cx, true, |p, n| { legacy(p, n, 2); p.platform_http_port = p.platform_p2p_port; });
    }
    SharedReg S3 {
        "shared_count_one" "providertx.cpp:AreShareAmountsValid#1:bad-protx-shares-count"
            |cx| shared(cx, |p, _| p.shares.truncate(1));
        "shared_count_nine" "providertx.cpp:AreShareAmountsValid#1:bad-protx-shares-count"
            |cx| shared(cx, |p, _| p.shares = (1..=9).map(|tag| tagged_share(tag, REGULAR_COLLATERAL / 9)).collect());
        "shared_amount_below_min" "providertx.cpp:AreShareAmountsValid#2:bad-protx-shares-amount"
            |cx| shared(cx, |p, _| amounts(p, [100 * COIN - 1, 900 * COIN + 1]));
        "shared_amount_above_collateral" "providertx.cpp:AreShareAmountsValid#2:bad-protx-shares-amount"
            |cx| shared(cx, |p, _| amounts(p, [REGULAR_COLLATERAL + 1, 100 * COIN]));
        "shared_amount_sum" "providertx.cpp:AreShareAmountsValid#3:bad-protx-shares-amount-sum"
            |cx| shared(cx, |p, _| amounts(p, [500 * COIN, 500 * COIN - 1]));
        "shared_early_period" "providertx.cpp:IsShareListTriviallyValid#1:bad-protx-shares-early-period"
            |cx| shared(cx, |p, _| p.early_period_blocks = MAX_EARLY_PERIOD + 1);
        "shared_owner_null" "providertx.cpp:IsShareListTriviallyValid#2:bad-protx-shares-key-null"
            |cx| shared(cx, |p, _| share(p, 0, |s| s.owner = [0; 20]));
        "shared_owner_twice" "providertx.cpp:IsShareListTriviallyValid#3:bad-protx-shares-dup-key"
            |cx| shared(cx, |p, _| { let owner = owner_of(p, 0); share(p, 1, |s| s.owner = owner); });
        "shared_refund_twice" "providertx.cpp:IsShareListTriviallyValid#4:bad-protx-shares-dup-refund"
            |cx| shared(cx, |p, _| { let refund = p.shares[0].script_refund().to_vec(); share(p, 1, |s| s.refund = refund); });
        "shared_refund_script" "providertx.cpp:IsShareListTriviallyValid#5:bad-protx-shares-payee"
            |cx| shared(cx, |p, _| share(p, 0, |s| s.refund = vec![OP_1]));
        "shared_reward_script" "providertx.cpp:IsShareListTriviallyValid#5:bad-protx-shares-payee"
            |cx| shared(cx, |p, _| share(p, 0, |s| s.reward = vec![OP_1]));
        "shared_refund_to_voting" "providertx.cpp:IsShareListTriviallyValid#7:bad-protx-shares-payee-reuse"
            |cx| shared(cx, |p, n| share(p, 0, |s| s.refund = p2pkh(&session(n).voting)));
        "shared_refund_to_owner" "providertx.cpp:IsShareListTriviallyValid#8:bad-protx-shares-payee-reuse"
            |cx| shared(cx, |p, _| { let owner = owner_of(p, 1); share(p, 0, |s| s.refund = keys::p2pkh_script(&owner)); });
        "shared_penalty_negative" "providertx.cpp:IsEarlyPenaltyValid#1:bad-protx-shares-penalty"
            |cx| shared(cx, |p, _| p.early_penalty = -1);
        "shared_penalty_of_min_share" "providertx.cpp:IsEarlyPenaltyValid#1:bad-protx-shares-penalty"
            |cx| shared(cx, |p, _| p.early_penalty = REGULAR_COLLATERAL / 2);
        "shared_penalty_without_period" "providertx.cpp:IsEarlyPenaltyValid#2:bad-protx-shares-penalty"
            |cx| shared(cx, |p, _| p.early_period_blocks = 0);
        "shared_external_collateral" "providertx.cpp:CProRegTx::IsTriviallyValid#5:bad-protx-shares-external"
            |cx| shared_paying(cx, payout(), |p, _| p.collateral_hash = TxHash::from(UNKNOWN), |_| {});
        "shared_template_unclaimed" "specialtxman.cpp:CheckSharedCollateralTemplateOutputs#2:bad-shared-collateral-create"
            |cx| shared(cx, |p, _| p.collateral_hash = TxHash::from(UNKNOWN));
        "shared_owner_key" "providertx.cpp:CProRegTx::IsTriviallyValid#6:bad-protx-shares-owner-key"
            |cx| shared(cx, |p, n| p.key_id_owner = keys::pubkey_hash(&session(n).collateral).into());
        "shared_payouts" "providertx.cpp:CProRegTx::IsTriviallyValid#7:bad-protx-shares-payouts"
            |cx| shared(cx, |p, _| p.payouts = split(&[10_000]));
        "shared_collateral_script" "specialtxman.cpp:CheckProRegTx#9:bad-protx-shares-collateral-script"
            |cx| shared_paying(cx, payout(), |_, _| {}, |_| {});
        "shared_join_sig" "specialtxman.cpp:CheckProRegTx#21:bad-protx-shares-sig"
            |cx| shared_paying(cx, SHARED_COLLATERAL_SCRIPT.to_vec(), |_, _| {}, |sigs| sigs.swap(0, 1));
    }
    UpServ S3 {
        "upserv_version_zero" "providertx.cpp:CProUpServTx::IsTriviallyValid#1:bad-protx-version"
            |cx| upserv(cx, |_| {}, |_| vec![0, 0]);
        "upserv_type" "providertx.cpp:CProUpServTx::IsTriviallyValid#3:bad-protx-type"
            |cx| upserv(cx, |_| {}, unknown_type);
        "upserv_netinfo_empty" "providertx.cpp:CProUpServTx::IsTriviallyValid#5:bad-protx-netinfo-empty"
            |cx| upserv(cx, |p| p.net_info = net_info(0, 3, false, true), plain);
    }
    UpReg S3 {
        "upreg_version_zero" "providertx.cpp:CProUpRegTx::IsTriviallyValid#1:bad-protx-version"
            |cx| cx.update(TxType::ProviderUpdateRegistrar, |_| Ok(vec![0, 0]));
        "upreg_mode" "providertx.cpp:CProUpRegTx::IsTriviallyValid#2:bad-protx-mode"
            |cx| upreg(cx, |p| p.mode = 1);
        "upreg_operator_null" "providertx.cpp:CProUpRegTx::IsTriviallyValid#3:bad-protx-key-null"
            |cx| upreg(cx, |p| p.pub_key_operator = null_key());
        "upreg_voting_null" "providertx.cpp:CProUpRegTx::IsTriviallyValid#3:bad-protx-key-null"
            |cx| upreg(cx, |p| p.key_id_voting = [0; 20].into());
    }
    UpRev S3 {
        "uprev_version_zero" "providertx.cpp:CProUpRevTx::IsTriviallyValid#1:bad-protx-version"
            |cx| uprev(cx, |_| {}, |_| vec![0, 0]);
        "uprev_reason" "providertx.cpp:CProUpRevTx::IsTriviallyValid#2:bad-protx-reason"
            |cx| uprev(cx, |p| p.reason = RevocationReason::from_base(4), plain);
    }
    Dis S3 {
        "dis_version_zero" "providertx.cpp:CProDisTx::IsTriviallyValid#1:bad-prodis-version"
            |cx| dis(cx, |p| p.version = 0);
        "dis_version_two" "providertx.cpp:CProDisTx::IsTriviallyValid#1:bad-prodis-version"
            |cx| dis(cx, |p| p.version = 2);
        "dis_sigs_none" "providertx.cpp:CProDisTx::IsTriviallyValid#2:bad-prodis-sig-count"
            |cx| dis(cx, |p| p.sigs = Vec::new());
        "dis_sigs_nine" "providertx.cpp:CProDisTx::IsTriviallyValid#2:bad-prodis-sig-count"
            |cx| dis(cx, |p| p.sigs = vec![compact_sig(); 9]);
        "dis_hash" "specialtxman.cpp:CheckProDisTx#2:bad-prodis-hash"
            |cx| dis(cx, |p| p.pro_tx_hash = TxHash::from(UNKNOWN));
        "dis_not_shared" "specialtxman.cpp:CheckProDisTxForList#2:bad-prodis-not-shared"
            |cx| dis(cx, |_| {});
    }
    UpShare S3 {
        "upshare_version_zero" "providertx.cpp:CProUpShareTx::IsTriviallyValid#1:bad-proupshare-version"
            |cx| upshare(cx, |p| p.version = 0);
        "upshare_sig_size" "providertx.cpp:CProUpShareTx::IsTriviallyValid#2:bad-proupshare-sig-size"
            |cx| upshare(cx, |p| { p.sig.pop(); });
        "upshare_payee_script" "providertx.cpp:CProUpShareTx::IsTriviallyValid#3:bad-proupshare-payee"
            |cx| upshare(cx, |p| p.script_reward = vec![OP_1].into());
        "upshare_hash" "specialtxman.cpp:CheckProUpShareTx#2:bad-proupshare-hash"
            |cx| upshare(cx, |p| p.pro_tx_hash = TxHash::from(UNKNOWN));
        "upshare_not_shared" "specialtxman.cpp:CheckProUpShareTx#3:bad-proupshare-not-shared"
            |cx| upshare(cx, |_| {});
    }
    UpSharedReg S3 {
        "upsharedreg_version_zero" "providertx.cpp:CProUpSharedRegTx::IsTriviallyValid#1:bad-proupsharedreg-version"
            |cx| upsharedreg(cx, |p| p.version = 0);
        "upsharedreg_operator_null" "providertx.cpp:CProUpSharedRegTx::IsTriviallyValid#2:bad-protx-key-null"
            |cx| upsharedreg(cx, |p| p.pub_key_operator = null_key());
        "upsharedreg_voting_null" "providertx.cpp:CProUpSharedRegTx::IsTriviallyValid#2:bad-protx-key-null"
            |cx| upsharedreg(cx, |p| p.key_id_voting = [0; 20].into());
        "upsharedreg_sigs_none" "providertx.cpp:CProUpSharedRegTx::IsTriviallyValid#4:bad-proupsharedreg-sig-count"
            |cx| upsharedreg(cx, |p| p.sigs = Vec::new());
        "upsharedreg_sigs_nine" "providertx.cpp:CProUpSharedRegTx::IsTriviallyValid#4:bad-proupsharedreg-sig-count"
            |cx| upsharedreg(cx, |p| p.sigs = vec![compact_sig(); 9]);
        "upsharedreg_hash" "specialtxman.cpp:CheckProUpSharedRegTx#2:bad-proupsharedreg-hash"
            |cx| upsharedreg(cx, |p| p.pro_tx_hash = TxHash::from(UNKNOWN));
        "upsharedreg_not_shared" "specialtxman.cpp:CheckProUpSharedRegTx#3:bad-proupsharedreg-not-shared"
            |cx| upsharedreg(cx, |_| {});
    }
    Lock S3 {
        "lock_payload_truncated" "assetlocktx.cpp:CheckAssetLockTx#6:bad-assetlocktx-payload"
            |cx| lock(cx, |_| {}, |tx| { tx.extra_payload.pop(); });
        "lock_change_to_template" "specialtxman.cpp:CheckSharedCollateralTemplateOutputs#1:bad-shared-collateral-create"
            |cx| lock(cx, |_| {}, |tx| tx.outputs[1].1 = SHARED_COLLATERAL_SCRIPT.to_vec());
        "lock_credit_zero" "assetlocktx.cpp:CheckAssetLockTx#10:bad-assetlocktx-credit-outofrange"
            |cx| lock(cx, |credits| credits[1] = 0, |_| {});
        "lock_credit_negative" "assetlocktx.cpp:CheckAssetLockTx#10:bad-assetlocktx-credit-outofrange"
            |cx| lock(cx, |credits| { credits[0] += 1; credits[1] = -1; }, |_| {});
        "lock_credit_above_max_money" "assetlocktx.cpp:CheckAssetLockTx#10:bad-assetlocktx-credit-outofrange"
            |cx| lock(cx, |credits| credits[1] = MAX_MONEY + 1, |_| {});
        "lock_credit_sum_above_max_money" "assetlocktx.cpp:CheckAssetLockTx#10:bad-assetlocktx-credit-outofrange"
            |cx| lock(cx, |credits| credits[1] = MAX_MONEY, |_| {});
    }
    Unlock S3 {
        "unlock_payload_truncated" "assetlocktx.cpp:CheckAssetUnlockTxImpl#4:bad-assetunlocktx-payload"
            |cx| { let mut tx = unlock(cx, credit::UNLOCK_V2)?; tx.extra_payload.pop(); Ok(tx) };
        "unlock_version_zero" "assetlocktx.cpp:CheckAssetUnlockTxImpl#5:bad-assetunlocktx-version"
            |cx| unlock(cx, 0);
        "unlock_version_three" "assetlocktx.cpp:CheckAssetUnlockTxImpl#5:bad-assetunlocktx-version"
            |cx| unlock(cx, credit::UNLOCK_V2 + 1);
    }
    Dis S5 {
        "dis_too_early" "specialtxman.cpp:CheckProDisTx#1:bad-prodis-too-early"
            |cx| dis(cx, |_| {});
    }
    UpShare S5 {
        "upshare_too_early" "specialtxman.cpp:CheckProUpShareTx#1:bad-proupshare-too-early"
            |cx| upshare(cx, |_| {});
    }
    UpSharedReg S5 {
        "upsharedreg_too_early" "specialtxman.cpp:CheckProUpSharedRegTx#1:bad-proupsharedreg-too-early"
            |cx| upsharedreg(cx, |_| {});
    }
    Unlock S5 {
        "unlock_version_two_before_v24" "assetlocktx.cpp:CheckAssetUnlockTxImpl#6:bad-assetunlocktx-version-2"
            |cx| unlock(cx, credit::UNLOCK_V2);
    }
}

/// What a builder reads: the parent's state, its coins and sessions, and the image's keys.
struct Cx<'a> {
    b: Body<'a>,
    at: &'a EvoAt,
    img: &'a EvoImage,
}

impl Cx<'_> {
    /// The first regular masternode the image registered.
    fn regular(&self) -> Result<[u8; 32], String> {
        self.b.image_mn(|d| !d.is_evo()).map(hash_of)
    }

    fn version(&self) -> u16 {
        version_at(self.b.w, self.b.height)
    }

    /// The transaction of `tx_type` paying a fee, its payload written by `write`.
    fn update(
        &mut self,
        tx_type: TxType,
        write: impl FnOnce(&TxPlan) -> Result<Vec<u8>, String>,
    ) -> Result<TxPlan, String> {
        let fee = self.b.fee()?;
        special_tx(self.b.w, tx_type.to_base(), &[], &fee, &[], Vec::new(), write)
    }

    /// `p` in its transaction, signed by the operator key of the image masternode `pro_tx_hash`
    /// and written by `encode`; `sig` is where the signature goes.
    fn operator_signed<P: Payload + SignedPayload>(
        &mut self,
        mut p: P,
        pro_tx_hash: [u8; 32],
        sig: fn(&mut P) -> &mut BlsEagerSig,
        encode: fn(P) -> Vec<u8>,
    ) -> Result<TxPlan, String> {
        let id = rpc_hash_hex(&pro_tx_hash);
        let mn = self.img.keys.mns.iter().find(|mn| mn.protx == id).ok_or("no operator key")?;
        let sk = &mn.operator_sk;
        self.update(P::TYPE, |tx| {
            p.set_inputs_hash(inputs_hash_of(tx));
            let hash = payload_sig_hash(&p).ok_or("no signature hash")?;
            *sig(&mut p) = bls_sig(sk, &hash);
            Ok(encode(p))
        })
    }
}

/// A registration of a fresh session with an internal collateral, after `edit`.
fn reg(
    cx: &mut Cx<'_>,
    evo: bool,
    edit: impl FnOnce(&mut ProRegTx, u32),
) -> Result<TxPlan, String> {
    cx.b.reg(evo, edit, |_| {}, None, plain)
}

/// A regular [`reg`] written by `encode`.
fn reg_as(
    cx: &mut Cx<'_>,
    edit: impl FnOnce(&mut ProRegTx, u32),
    encode: impl FnOnce(ProRegTx) -> Vec<u8>,
) -> Result<TxPlan, String> {
    cx.b.reg(false, edit, |_| {}, None, encode)
}

/// Rewrites the ExtAddr payload `p` of session `n` as one of `version` 1 or 2.
fn legacy(p: &mut ProRegTx, n: u32, version: u16) {
    let evo = p.platform_node_id.is_some();
    p.version = pro_tx_version(version);
    p.net_info = net_info(n, version, evo, false);
    p.script_payout = payout().into();
    p.payouts = Vec::new();
    (p.platform_p2p_port, p.platform_http_port) = platform_ports(n, version, evo);
    if version == 1 {
        p.pub_key_operator = legacy_key(&p.pub_key_operator);
    }
}

/// `p`'s bytes with a masternode type Core has no value for, after the version.
fn unknown_type<P: ToBsdk>(p: P) -> Vec<u8> {
    let mut bytes = p.to_bytes();
    bytes[2..4].copy_from_slice(&2u16.to_le_bytes());
    bytes
}

/// An operator key that decodes to no point.
fn null_key() -> BlsLazyPk {
    BlsLazyPk::from_bytes(&[0; 48], BlsSchemeSource::Version(BlsSchemeKind::Basic))
}

/// Payouts of `rewards`, each to a script of its own.
fn split(rewards: &[u16]) -> Vec<PayoutShare> {
    let script = |i: usize| keys::p2pkh_script(&[0x40 + i as u8; 20]);
    rewards.iter().enumerate().map(|(i, r)| PayoutShare::new(script(i).into(), *r)).collect()
}

/// `edit` on the extended network info's purposes of `p`: Core P2P, then an evo's Platform P2P
/// and HTTPS.
fn entries(p: &mut ProRegTx, edit: impl FnOnce(&mut Vec<(NIPurpose, Vec<NIEntry>)>)) {
    if let NetInfo::Extended(ext) = &p.net_info {
        let mut groups = ext.groups().to_vec();
        edit(&mut groups);
        p.net_info = NetInfo::Extended(NetInfoV2::new(1, groups));
    }
}

fn ipv4(host: u8, port: u16) -> NIEntry {
    NIEntry::Service(ServiceV2::new(AddrV2::Ipv4([127, 0, 0, host]), port))
}

const V6_LOOPBACK: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
const V4_LOOPBACK: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 127, 0, 0, 1];

fn ipv6(port: u16) -> NIEntry {
    NIEntry::Service(ServiceV2::new(AddrV2::Ipv6(V6_LOOPBACK), port))
}

fn domain() -> NIEntry {
    NIEntry::Domain {
        name: b"platform.example.com".to_vec(),
        port: 443,
    }
}

fn service_v1(addr: [u8; 16], port: u16) -> NetInfo {
    NetInfo::Legacy(NetInfoV1::new(ServiceV1::new(AddrV1::from_bytes(addr), port)))
}

/// The parts of a [`CollateralShare`], which a case edits.
struct Share {
    amount: i64,
    refund: Vec<u8>,
    reward: Vec<u8>,
    owner: [u8; 20],
}

impl Share {
    fn of(s: &CollateralShare) -> Share {
        Share {
            amount: s.amount(),
            refund: s.script_refund().to_vec(),
            reward: s.script_reward().to_vec(),
            owner: *s.key_id_owner().as_bytes(),
        }
    }

    fn build(self) -> CollateralShare {
        CollateralShare::new(self.amount, self.refund.into(), self.reward.into(), self.owner.into())
    }
}

fn share(p: &mut ProRegTx, i: usize, edit: impl FnOnce(&mut Share)) {
    let mut s = Share::of(&p.shares[i]);
    edit(&mut s);
    p.shares[i] = s.build();
}

fn amounts(p: &mut ProRegTx, amounts: [i64; 2]) {
    for (i, amount) in amounts.into_iter().enumerate() {
        share(p, i, |s| s.amount = amount);
    }
}

fn owner_of(p: &ProRegTx, i: usize) -> [u8; 20] {
    Share::of(&p.shares[i]).owner
}

/// A share of `amount` whose owner and refund are `tag`'s.
fn tagged_share(tag: u8, amount: i64) -> CollateralShare {
    Share {
        amount,
        refund: keys::p2pkh_script(&[tag; 20]),
        reward: Vec::new(),
        owner: [tag ^ 0xff; 20],
    }
    .build()
}

/// A shared registration of a regular masternode, after `edit`.
fn shared(cx: &mut Cx<'_>, edit: impl FnOnce(&mut ProRegTx, u32)) -> Result<TxPlan, String> {
    shared_paying(cx, SHARED_COLLATERAL_SCRIPT.to_vec(), edit, |_| {})
}

/// A shared registration of a regular masternode: two halves owned by two sessions' owner keys,
/// an early period with a penalty, and its collateral output paying `script`. Each share's owner
/// signs the consent digest of the payload after `edit`; `sigs` then edits the signatures.
fn shared_paying(
    cx: &mut Cx<'_>,
    script: Vec<u8>,
    edit: impl FnOnce(&mut ProRegTx, u32),
    sigs: impl FnOnce(&mut Vec<JoinSig>),
) -> Result<TxPlan, String> {
    let (n, reg) = cx.b.internal(false)?;
    let owners = [session(n).owner, session(cx.b.session()?).owner];
    let (coins, _, _) = protx::reg_funds(n, &reg)?;
    let mut p = protx::reg_payload(cx.b.w, cx.b.height, n, &reg);
    p.key_id_owner = [0; 20].into();
    p.payouts = Vec::new();
    p.shares = (0..2)
        .map(|i| {
            Share {
                amount: REGULAR_COLLATERAL / 2,
                refund: keys::p2pkh_script(&[0x11 * (i as u8 + 1); 20]),
                reward: Vec::new(),
                owner: keys::pubkey_hash(&owners[i]),
            }
            .build()
        })
        .collect();
    p.early_period_blocks = 100;
    p.early_penalty = COIN;
    edit(&mut p, n);
    let fee = cx.b.fee()?;
    let outputs = vec![(REGULAR_COLLATERAL, script)];
    let tx_type = ProRegTx::TYPE.to_base();
    special_tx(cx.b.w, tx_type, &coins, &fee, &[], outputs, |tx| {
        p.inputs_hash = inputs_hash_of(tx);
        let digest = sha256d(&p.shared_consent_bytes(&tx.raw()));
        p.join_sigs = (0..p.shares.len())
            .map(|i| {
                let sig = sign_compact(&digest, &owners[i % 2], true);
                JoinSig::decode(&mut &sig[..]).map_err(|e| format!("a join signature: {e:?}"))
            })
            .collect::<Result<_, _>>()?;
        sigs(&mut p.join_sigs);
        Ok(p.to_bytes())
    })
}

/// A service update of a regular image masternode to a fresh session's service, after `edit`.
fn upserv(
    cx: &mut Cx<'_>,
    edit: impl FnOnce(&mut ProUpServTx),
    encode: fn(ProUpServTx) -> Vec<u8>,
) -> Result<TxPlan, String> {
    let (dmn, n) = (cx.regular()?, cx.b.session()?);
    let mut p = serv_payload(cx.b.w, cx.b.height, n, false, dmn);
    edit(&mut p);
    cx.operator_signed(p, dmn, |p| &mut p.sig, encode)
}

/// A registrar update of a regular image masternode, after `edit`.
fn upreg(cx: &mut Cx<'_>, edit: impl FnOnce(&mut ProUpRegTx)) -> Result<TxPlan, String> {
    let dmn = cx.b.image_mn(|d| !d.is_evo())?;
    cx.b.upreg(dmn, edit, None)
}

/// A revocation of a regular image masternode, after `edit`.
fn uprev(
    cx: &mut Cx<'_>,
    edit: impl FnOnce(&mut ProUpRevTx),
    encode: fn(ProUpRevTx) -> Vec<u8>,
) -> Result<TxPlan, String> {
    let dmn = cx.regular()?;
    let mut p = rev_payload(cx.version(), dmn);
    edit(&mut p);
    cx.operator_signed(p, dmn, |p| &mut p.sig, encode)
}

/// A 65-byte signature by no one.
fn compact_sig<T: BaseCodec>() -> T {
    T::decode(&mut &[1; COMPACT_SIG][..]).expect("any 65 bytes decode")
}

/// A dissolution of a regular image masternode, after `edit`.
fn dis(cx: &mut Cx<'_>, edit: impl FnOnce(&mut ProDisTx)) -> Result<TxPlan, String> {
    let mut p = ProDisTx {
        version: 1,
        pro_tx_hash: TxHash::from(cx.regular()?),
        actor_index: 0,
        sigs: vec![compact_sig()],
    };
    edit(&mut p);
    cx.update(TxType::ProviderDissolve, |_| Ok(p.to_bytes()))
}

/// A share update of a regular image masternode, after `edit`.
fn upshare(cx: &mut Cx<'_>, edit: impl FnOnce(&mut ProUpShareTx)) -> Result<TxPlan, String> {
    let mut p = ProUpShareTx {
        version: 1,
        pro_tx_hash: TxHash::from(cx.regular()?),
        share_index: 0,
        script_reward: payout().into(),
        inputs_hash: InputsHash::from_lendian([0; 32]),
        sig: vec![1; COMPACT_SIG],
    };
    edit(&mut p);
    cx.update(TxType::ProviderUpdateShare, |tx| {
        p.inputs_hash = inputs_hash_of(tx);
        Ok(p.to_bytes())
    })
}

/// A shared registrar update of a regular image masternode, after `edit`.
fn upsharedreg(
    cx: &mut Cx<'_>,
    edit: impl FnOnce(&mut ProUpSharedRegTx),
) -> Result<TxPlan, String> {
    let n = cx.b.session()?;
    let mut p = ProUpSharedRegTx {
        version: 1,
        pro_tx_hash: TxHash::from(cx.regular()?),
        pub_key_operator: operator_key(2 * n),
        key_id_voting: keys::pubkey_hash(&session(n).voting).into(),
        inputs_hash: InputsHash::from_lendian([0; 32]),
        sigs: vec![compact_sig(); 2],
    };
    edit(&mut p);
    cx.update(TxType::ProviderUpdateSharedRegistrar, |tx| {
        p.inputs_hash = inputs_hash_of(tx);
        Ok(p.to_bytes())
    })
}

/// An asset lock of three credits of one DASH after `credits`' change, its return output paying
/// the three, then changed by `edit` and signed.
fn lock(
    cx: &mut Cx<'_>,
    credits: fn(&mut [i64; 3]),
    edit: fn(&mut TxPlan),
) -> Result<TxPlan, String> {
    let (w, height) = (cx.b.w, cx.b.height);
    let coin = credit::ops::lock_coin(w, cx.b.parent, height, &BTreeSet::new())?;
    let mut values = [COIN; 3];
    let whole: i64 = values.iter().sum();
    credits(&mut values);
    let paid: Vec<_> = values.iter().map(|v| (*v, coin.lock.script_pubkey())).collect();
    let mut tx = credit::asset_lock(&coin, &paid, credit::version_at(w, height));
    tx.outputs[0].0 = whole;
    tx.outputs[1].0 = coin.value - whole - credit::LOCK_FEE;
    edit(&mut tx);
    let ring = w.evo.as_ref().map(|e| &e.mirror().keys);
    evo::sign_spends(ring, &mut tx, std::slice::from_ref(&coin))?;
    Ok(tx)
}

/// An asset unlock at payload `version`, signed by the platform quorum of its index.
fn unlock(cx: &mut Cx<'_>, version: u8) -> Result<TxPlan, String> {
    let (w, parent) = (cx.b.w, cx.b.parent);
    let index = credit::fresh_index(&cx.at.pool, &[]);
    let row = credit::unlock_quorum(w, parent, index).ok_or("no platform quorum signs")?;
    let paid = vec![(credit::ops::SMALL, Lock::True.script_pubkey())];
    let quorum = w.quorums.rows[row].quorum_hash;
    let unsigned = credit::asset_unlock(version, index, cx.b.height - 1, quorum, paid);
    credit::sign_unlock(w, parent, unsigned, Some(row))
}

/// What both sides answered a case with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    /// The reply, the reject's reason.
    pub reply: String,
    /// The `BlockValidationResult` of the attempt's `R` record.
    pub class: String,
}

/// Core and the node on one cut's tip, which no case moves.
pub struct Session {
    core: CoreSut,
    node: NodeSide,
    img: EvoImage,
    world: World,
    at: Arc<EvoAt>,
    /// Both sides' state at the tip.
    post: Post,
    _dir: tempfile::TempDir,
}

impl Session {
    /// Both sides at `schedule`'s cut; `None` where the images are not present.
    pub fn open(schedule: Schedule) -> Result<Option<Session>, String> {
        let img = match load_cut(schedule.name()) {
            Ok(img) => img,
            Err(LoadError::MissingDefault(_)) => return Ok(None),
            Err(e) => return Err(format!("{}: {e}", schedule.name())),
        };
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let (mut node, _) = NodeSide::start(Pin::V24_0, schedule, dir.path())?;
        let (mut core, _) = CoreSut::start(Pin::V24_0, schedule)?;
        let n = node.restore(img.input_clock())?;
        let c = core.restore(img.input_clock())?;
        same("restore", judge(&c.step, &n, &[]))?;
        let mut world = img.world(schedule);
        world.loaded();
        let tip = world.tip;
        let at = evo::state(&mut world, tip)?;
        Ok(Some(Session {
            core,
            node,
            img,
            world,
            at,
            post: c.step.post,
            _dir: dir,
        }))
    }

    /// `op` on both sides, judged the same: Core's step.
    fn step(&mut self, op: &ChainOp) -> Result<Step, String> {
        let c = self.core.step(op)?;
        if c.tainted {
            return Err("a tie decided Core's step".into());
        }
        let n = self.node.step(op).map_err(|u| format!("the node: {u:?}"))?;
        same(&format!("Core answers {:?}", c.step.class(op)), judge(&c.step, &n, &[]))?;
        if chain_state(&c.step.post) != chain_state(&self.post) {
            return Err("the chain's state moved".into());
        }
        Ok(c.step)
    }

    /// The block on the tip carrying `build`'s transaction, sealed. The coinbase commits to the
    /// whole block where the model applies the transaction. Where the model refuses it, only the
    /// asset unlock root does: Core reads that one before the transaction, the rest after it.
    fn block(&mut self, build: Build) -> Result<Vec<u8>, String> {
        let parent = self.world.tip;
        let tx = build(&mut Cx {
            b: Body::new(&self.world, &self.at.list, parent, &BTreeSet::new()),
            at: &self.at,
            img: &self.img,
        })?;
        let w = &mut self.world;
        let mut txs = vec![TxPlan::simple(Vec::new(), Vec::new())];
        txs.extend(due_commitments(w, parent, w.blocks[parent].height + 1));
        w.tag += 1;
        let tag = w.tag;
        let mut bare = BlockPlan {
            prev: w.blocks[parent].hash,
            version: VERSION_BITS_TOP,
            time: w.blocks[parent].time + SPACING,
            bits: REGTEST_BITS,
            txs,
            merkle_override: None,
        };
        let mut plan = bare.clone();
        plan.txs.push(tx);
        if evo::seal(w, parent, &mut plan, tag, |_| {}).is_err() {
            let mut d = evo::seal(w, parent, &mut bare, tag, |_| {})?;
            let full = decode_block(&mut &plan.build().bytes[..])
                .map_err(|e| format!("the block decodes: {e:?}"))?
                .into_value();
            d.unlocks_root = asset_unlocks_merkle_root(&full);
            plan.txs[0] = d.coinbase(tag);
        }
        Ok(plan.build().bytes)
    }

    /// Each of `builder`'s unbroken transactions, proposed to both sides on the tip: they accept it,
    /// or refuse it where it needs a shared masternode.
    pub fn control(&mut self, builder: Builder) -> Result<(), String> {
        let v24 = version_at(&self.world, self.world.blocks[self.world.tip].height + 1) >= 3;
        for &(shape, build, refused) in builder.shapes(v24) {
            let of = |e: String| format!("{}'s control ({shape}): {e}", builder.name());
            let op = ChainOp::Proposal(self.block(build).map_err(of)?);
            let class = self.step(&op).map_err(of)?.class(&op);
            let want = refused.map_or(ReplyClass::Ok, |r| ReplyClass::Reject(r.to_owned()));
            if class != want {
                return Err(of(format!("{class:?}, not {want:?}")));
            }
        }
        Ok(())
    }

    /// `case`'s block submitted to both sides: they refuse it alike with its reject, by an attempt
    /// whose record names the class "consensus", and stay at the tip.
    pub fn run(&mut self, case: &Case) -> Result<Refusal, String> {
        let op = ChainOp::Block(self.block(case.build)?);
        let step = self.step(&op)?;
        let class = step.class(&op);
        let ReplyClass::Reject(reply) = &class else {
            return Err(format!("both sides answer {class:?}"));
        };
        let mut census = Census::default();
        census.credit(Some((case.reason(), case.occurrence)), &class);
        if census.inventory.get(case.occurrence) != Some(&1) {
            return Err(format!("both sides refuse it with {reply}"));
        }
        let rejects: Vec<_> = step
            .records
            .iter()
            .filter_map(|r| match r {
                Record::Outcome(o) if o.kind() == Kind::Reject => o.s().get("cls"),
                _ => None,
            })
            .collect();
        let [SdValue::Str(cls)] = rejects[..] else {
            return Err(format!("not one reject record: {rejects:?}"));
        };
        let class = String::from_utf8_lossy(cls).into_owned();
        if class != CLASS {
            return Err(format!("both sides refuse it with class {class}"));
        }
        Ok(Refusal {
            reply: reply.clone(),
            class,
        })
    }
}

fn same(what: &str, j: Judgement) -> Result<(), String> {
    match j {
        Judgement::Same(_) => Ok(()),
        j => Err(format!("{what}: {j:?}")),
    }
}

/// `post` without what a refused block leaves behind: its index entry, and the headers, tips and
/// flush counts that follow from it.
fn chain_state(post: &Post) -> Post {
    Post {
        flush_delta: Default::default(),
        flushes: None,
        persisted: None,
        best_header: None,
        best_invalid: None,
        index: None,
        tips: None,
        ..post.clone()
    }
}

/// `census/payload-rejects.json`: every case, for `l3-census.py`.
pub fn listed() -> Value {
    let rows: Vec<Value> = CASES
        .iter()
        .map(|c| {
            json!({
                "case": c.name,
                "builder": c.builder.name(),
                "cut": c.schedule.name(),
                "occurrence": c.occurrence,
            })
        })
        .collect();
    json!({"cases": rows})
}
