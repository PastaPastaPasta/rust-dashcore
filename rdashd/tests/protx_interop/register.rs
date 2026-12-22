//! Registrations by `register_fund`, `register`, `register_prepare` with `register_submit`, and
//! `register_fund_evo`, under the rules before and after V24.

use serde_json::{Value, json};

use crate::common::net::{Json, as_array, as_i64, as_str, field, try_field};
use crate::nodes::{Operator, Pair};

/// An EvoNode's Platform fields.
pub struct Platform {
    pub node_id: String,
    pub p2p: u16,
    pub https: u16,
}

impl Platform {
    pub fn new(pair: &Pair) -> Platform {
        Platform {
            node_id: pair.operator().public[..40].to_owned(),
            p2p: pair.port(),
            https: pair.port(),
        }
    }

    /// The fields as arguments: version 2 takes ports, version 3 lists of addresses.
    pub fn args(&self, version: i64) -> Vec<Value> {
        let endpoint = |port: u16| match version {
            2 => json!(port.to_string()),
            _ => json!([format!("127.0.0.1:{port}")]),
        };
        vec![json!(self.node_id), endpoint(self.p2p), endpoint(self.https)]
    }
}

/// What a masternode's state must hold.
pub struct Masternode {
    pub service: String,
    pub owner: String,
    pub operator: Operator,
    pub voting: String,
    /// In percent.
    pub operator_reward: u32,
    /// Addresses and their parts of 10000.
    pub payouts: Vec<(String, i64)>,
    pub platform: Option<Platform>,
}

impl Masternode {
    /// A masternode with keys of `maker`'s wallet and one payout.
    pub fn new(pair: &Pair, maker: usize) -> Masternode {
        Masternode {
            service: pair.service(),
            owner: pair.address(maker),
            operator: pair.operator(),
            voting: pair.address(maker),
            operator_reward: 0,
            payouts: vec![(pair.address(maker), 10_000)],
            platform: None,
        }
    }

    /// The arguments every registration takes after its collateral.
    pub fn args(&self, version: i64) -> Vec<Value> {
        let mut args = vec![
            json!([self.service]),
            json!(self.owner),
            json!(self.operator.public),
            json!(self.voting),
            json!(self.operator_reward),
            payouts_arg(&self.payouts),
        ];
        if let Some(platform) = &self.platform {
            args.extend(platform.args(version));
        }
        args
    }

    pub fn check(&self, state: &Json, version: i64) {
        assert_eq!(as_i64(field(state, "version")), version);
        assert_eq!(as_str(field(state, "ownerAddress")), self.owner);
        assert_eq!(as_str(field(state, "votingAddress")), self.voting);
        assert_eq!(as_str(field(state, "pubKeyOperator")), self.operator.public);
        assert_eq!(as_i64(field(state, "PoSeBanHeight")), -1);
        assert_eq!(address(state, "core_p2p"), self.service);
        assert_eq!(payouts(state), self.payouts);
        if let Some(platform) = &self.platform {
            assert_eq!(as_str(field(state, "platformNodeID")), platform.node_id);
            assert_eq!(address(state, "platform_p2p"), format!("127.0.0.1:{}", platform.p2p));
            assert_eq!(address(state, "platform_https"), format!("127.0.0.1:{}", platform.https));
        }
    }
}

/// One payout as an address, several as a list.
pub fn payouts_arg(payouts: &[(String, i64)]) -> Value {
    match payouts {
        [(address, 10_000)] => json!(address),
        _ => payouts
            .iter()
            .map(|(address, reward)| json!({"address": address, "reward": reward}))
            .collect(),
    }
}

fn payouts(state: &Json) -> Vec<(String, i64)> {
    if let Some(address) = try_field(state, "payoutAddress") {
        return vec![(as_str(address).to_owned(), 10_000)];
    }
    as_array(field(state, "payouts"))
        .iter()
        .map(|payout| {
            (as_str(field(payout, "address")).to_owned(), as_i64(field(payout, "reward")))
        })
        .collect()
}

/// The first address a state lists for `purpose`.
fn address<'a>(state: &'a Json, purpose: &str) -> &'a str {
    as_str(&as_array(field(field(state, "addresses"), purpose))[0])
}

/// The addresses one maker's registrations under one version spend from.
struct Coins {
    /// Pays `register_fund`.
    funded: String,
    /// Pays `register_fund_evo`.
    evo: String,
    /// The collateral of `register`, in the maker's wallet.
    collateral: String,
    /// The collateral of `register_prepare`, in the other node's wallet.
    foreign: String,
    fees: String,
}

impl Coins {
    fn new(pair: &Pair, maker: usize) -> Coins {
        Coins {
            funded: pair.address(maker),
            evo: pair.address(maker),
            collateral: pair.address(maker),
            foreign: pair.address(1 - maker),
            fees: pair.address(maker),
        }
    }
}

pub fn flow(pair: &Pair) {
    let versions = [2, 3];
    let coins = versions.map(|_| [0, 1].map(|maker| Coins::new(pair, maker)));
    // Paid at once, before a collateral exists that a later payment could select.
    for who in [0, 1] {
        let payments: Vec<(&str, u32)> = coins
            .iter()
            .flat_map(|makers| {
                let own = &makers[who];
                [
                    (own.funded.as_str(), 1001),
                    (&own.evo, 4001),
                    (&own.collateral, 1000),
                    (&own.fees, 10),
                    (&makers[1 - who].foreign, 1000),
                ]
            })
            .collect();
        pair.fund(who, &payments);
    }
    for (makers, version) in coins.iter().zip(versions) {
        if version == 3 {
            pair.activate_v24();
        }
        for (maker, coins) in makers.iter().enumerate() {
            registrations(pair, maker, coins, version);
        }
    }
}

fn registrations(pair: &Pair, maker: usize, coins: &Coins, version: i64) {
    let checker = 1 - maker;

    refusals(pair, maker, coins, version);

    let mut masternode = Masternode::new(pair, maker);
    if version == 3 {
        masternode.payouts = vec![(pair.address(maker), 7_500), (pair.address(checker), 2_500)];
    }
    let collateral = pair.address(maker);
    let args = [vec![json!(collateral)], masternode.args(version), vec![json!(coins.funded)]];
    let hash = pair.protx_text(maker, "register_fund", args.concat());
    masternode.check(&pair.step(maker, &hash, &hash), version);
    for who in [maker, checker] {
        let info = pair.protx(who, "info", json!([hash]));
        let has_owner_key = field(field(&info, "wallet"), "hasOwnerKey").get_bool();
        assert_eq!(has_owner_key, Ok(who == maker), "node {who}");
    }

    let masternode = Masternode::new(pair, maker);
    let (txid, vout) = pair.coin(maker, &coins.collateral);
    let args = [
        vec![json!(txid), json!(vout)],
        masternode.args(version),
        vec![json!(coins.fees), json!(false)],
    ];
    let tx = pair.protx_text(maker, "register", args.concat());
    let hash = pair.text(checker, "sendrawtransaction", json!([tx]));
    masternode.check(&pair.step(maker, &hash, &hash), version);

    let masternode = Masternode::new(pair, maker);
    let (txid, vout) = pair.coin(checker, &coins.foreign);
    let args = [vec![json!(txid), json!(vout)], masternode.args(version), vec![json!(coins.fees)]];
    let prepared = pair.protx(maker, "register_prepare", args.concat());
    assert_eq!(as_str(field(&prepared, "collateralAddress")), coins.foreign);
    let (tx, message) = (as_str(field(&prepared, "tx")), as_str(field(&prepared, "signMessage")));
    let sign = |address: &str| pair.text(checker, "signmessage", json!([address, message]));
    let wrong = sign(&pair.address(checker));
    pair.fails(maker, "register_submit", json!([tx, wrong]), -1, "bad-protx-sig");
    let hash = pair.protx_text(maker, "register_submit", json!([tx, sign(&coins.foreign)]));
    masternode.check(&pair.step(maker, &hash, &hash), version);

    let mut masternode = Masternode::new(pair, maker);
    masternode.platform = Some(Platform::new(pair));
    let collateral = pair.address(maker);
    let args = |masternode: &Masternode| {
        [vec![json!(collateral)], masternode.args(version), vec![json!(coins.evo)]].concat()
    };
    if version == 3 {
        let single = std::mem::replace(
            &mut masternode.payouts,
            vec![(pair.address(maker), 5_000), (pair.address(maker), 5_000)],
        );
        let several = args(&masternode);
        pair.fails(maker, "register_fund_evo", several, -1, "bad-protx-payouts-evo");
        masternode.payouts = single;
    }
    let hash = pair.protx_text(maker, "register_fund_evo", args(&masternode));
    masternode.check(&pair.step(maker, &hash, &hash), version);
}

/// Calls that fail before anything is sent, the same on both nodes.
fn refusals(pair: &Pair, maker: usize, coins: &Coins, version: i64) {
    let masternode = Masternode::new(pair, maker);
    let [service, owner, operator, voting, reward, payout] =
        <[Value; 6]>::try_from(masternode.args(version)).expect("six arguments");
    let collateral = json!(pair.address(maker));
    let args = |collateral: &Value, payouts: &Value, fees: &str| {
        json!([collateral, service, owner, operator, voting, reward, payouts, fees])
    };

    pair.both_fail(
        "register_fund",
        args(&json!("nowhere"), &payout, &coins.fees),
        -5,
        "invalid collateral address: nowhere",
    );
    pair.both_fail(
        "register_fund",
        args(&collateral, &json!([]), &coins.fees),
        -8,
        "payouts must contain at least one entry",
    );
    if version == 2 {
        pair.both_fail(
            "register_fund",
            args(&collateral, &json!([{"address": payout, "reward": 10_000}]), &coins.fees),
            -8,
            "payouts array requires provider transaction version 3",
        );
    }
    let empty = pair.address(maker);
    pair.both_fail(
        "register_fund",
        args(&collateral, &payout, &empty),
        -32603,
        &format!("No funds at specified address {empty}"),
    );
}
