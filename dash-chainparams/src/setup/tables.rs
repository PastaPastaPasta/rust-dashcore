//
// Copyright (c) 2026-present, The Dash Core developers
// SPDX-License-Identifier: MIT
// See the accompanying file LICENSE or https://opensource.org/license/MIT
//

//! Per-network values outside [`ChainParams`](crate::ChainParams), at
//! v24.1.0-rc.4. Core's runtime policy is [`ChainPolicy`](crate::ChainPolicy).

use super::{AssumeutxoData, HardCodedPins};
use crate::Network;

use bitcoin_units::BlockHeight;
use dash_num::Hash256;
use hex_conservative::hex;

/// The per-network values a [`ChainSetup`](super::ChainSetup) holds besides
/// the ones of [`ChainParams`](crate::ChainParams).
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) struct Extras {
    /// Whether a masternode's external IP must be routable.
    pub(super) require_routable_external_ip: bool,
    /// Whether several masternode addresses may share a network group.
    pub(super) allow_multiple_addresses_from_group: bool,
    /// Seconds before an LLMQ connection is retried.
    pub(super) llmq_connection_retry_timeout: i32,
    /// Seconds until a fulfilled request expires.
    pub(super) fulfilled_request_expire_time: i32,
    /// Values Core hard-codes outside its chain parameters.
    pub(super) pins: HardCodedPins,
}

/// Core's `TESTNET_LLMQ_25_67_ACTIVATION_HEIGHT` (quirk 34).
const LLMQ_25_67_ACTIVATION_HEIGHT: BlockHeight = BlockHeight::from_u32(847_000);

/// Hard-coded pins of every chain but mainnet.
const TEST_PINS: HardCodedPins = HardCodedPins {
    pre_dgw_tolerance_until: None,
    llmq_25_67_activation_height: LLMQ_25_67_ACTIVATION_HEIGHT,
};

/// The values of `network`.
pub(super) const fn extras(network: Network) -> Extras {
    match network {
        Network::Main => Extras {
            require_routable_external_ip: true,
            allow_multiple_addresses_from_group: false,
            llmq_connection_retry_timeout: 60,
            fulfilled_request_expire_time: 60 * 60,
            pins: HardCodedPins {
                pre_dgw_tolerance_until: Some(BlockHeight::from_u32(68_589)),
                llmq_25_67_activation_height: LLMQ_25_67_ACTIVATION_HEIGHT,
            },
        },
        Network::Testnet3 => Extras {
            require_routable_external_ip: true,
            allow_multiple_addresses_from_group: false,
            llmq_connection_retry_timeout: 60,
            fulfilled_request_expire_time: 5 * 60,
            pins: TEST_PINS,
        },
        Network::Devnet => Extras {
            require_routable_external_ip: true,
            allow_multiple_addresses_from_group: true,
            llmq_connection_retry_timeout: 60,
            fulfilled_request_expire_time: 5 * 60,
            pins: TEST_PINS,
        },
        Network::Regtest => Extras {
            require_routable_external_ip: false,
            allow_multiple_addresses_from_group: true,
            llmq_connection_retry_timeout: 1,
            fulfilled_request_expire_time: 5 * 60,
            pins: TEST_PINS,
        },
    }
}

/// The BIP155-serialized fixed seed addresses of `network`.
pub(super) const fn fixed_seeds(network: Network) -> &'static [u8] {
    match network {
        Network::Main => &MAINNET_FIXED_SEEDS_V24,
        Network::Testnet3 => &TESTNET_FIXED_SEEDS_V24,
        Network::Devnet | Network::Regtest => &[],
    }
}

/// The assumeutxo snapshots `network` trusts.
pub(super) const fn assumeutxo(network: Network) -> &'static [AssumeutxoData] {
    match network {
        Network::Main => &MAINNET_ASSUMEUTXO_V24,
        Network::Testnet3 => &TESTNET_ASSUMEUTXO_V24,
        Network::Regtest => &REGTEST_ASSUMEUTXO_V24,
        Network::Devnet => &[],
    }
}

const fn snapshot(
    height: u32,
    chain_tx: u32,
    [hash, evo_hash, block_hash]: [[u8; 32]; 3],
) -> AssumeutxoData {
    AssumeutxoData {
        height: BlockHeight::from_u32(height),
        hash_serialized: Hash256::from_bendian(hash),
        evo_hash: Some(Hash256::from_bendian(evo_hash)),
        chain_tx,
        block_hash: Hash256::from_bendian(block_hash),
    }
}

static MAINNET_ASSUMEUTXO_V24: [AssumeutxoData; 1] = [snapshot(
    2588700,
    71916486,
    [
        hex!("1b09fc9d5bd191ed0a030eb8c813448fe9246d139f17cd8b67e2e972138315bf"),
        hex!("198a5370fe49dc93db9aeb0ff41d8fb33a487492e0710114ba3cbdd05054d267"),
        hex!("000000000000001a4276985a037421a4fc7f3a279e90938f42fd28dbbba5a130"),
    ],
)];

static TESTNET_ASSUMEUTXO_V24: [AssumeutxoData; 1] = [snapshot(
    1599687,
    9019675,
    [
        hex!("4ba6fb243e38624fac1f2f434027b381c3cdf900f3da981e996d113be148d772"),
        hex!("574ddf5486e18f81998b2a49a37b7ba9562ac4e134d14a7225bdd04b0c1b4afd"),
        hex!("0000006e4b85a1f38f3224ead2865de8e7f29d98229b58b00a1b1bedab624872"),
    ],
)];

static REGTEST_ASSUMEUTXO_V24: [AssumeutxoData; 3] = [
    snapshot(
        110,
        111,
        [
            hex!("ffb210087e1ed14526c0c08a3ec3a7c8e288079eaa68acb87d3d4d9fd746079f"),
            [0; 32],
            hex!("729bcb1479ff9f4968439f0276bd76bcb2de0f0720b7a16f383321f6a41cb238"),
        ],
    ),
    snapshot(
        200,
        201,
        [
            hex!("2306cbae1e872114c240dfc4a39233aa9e708e36f4edfc2694ca4cb7942cfe8c"),
            [0; 32],
            hex!("2188a7af6c25473f23e766094fd17d982cd116f26c7d256bccc7fcdf23f7e11d"),
        ],
    ),
    snapshot(
        299,
        334,
        [
            hex!("2ee1812c676957d3ea0223ff45b2ade86c9e3fff43c6a2be26650ea53331eebf"),
            hex!("bbf56141a3674075027760a62350be3369ffaff0b069882217a9d7bfd6f31d6b"),
            hex!("0851a2c4118a9177be8018a94df4f6d5206d90beba3619bddf7e0213e7779bc6"),
        ],
    ),
];

#[rustfmt::skip]
static MAINNET_FIXED_SEEDS_V24: [u8; 3072] = hex!(concat!(
  "0420c236fcafff7c46843e7526acea2ad4f1b121960194a81b0a1751cf5f521bc0db270f0420bd5122cffe98c0cf84a5",
  "b03d5f2ba5734217e47bc0fcc4fa898855f608b09b6c270f0420ae08410ddf89564f35fc2a45513e094181c7e3847d25",
  "7f7122f895e47092a55b270f04209d329c4d1e352dbd4982b9a5664f455256ac5db3e7e3393eac8122102f23260d270f",
  "04208bbac444c33030b335eb47489c8fcce446b5f5fbd1a3fb5927aeedcd4e36014d270f04208930b33f2cb6c3801b5e",
  "7020746e34cc21dcef70e92d6e931406c04629df6e86270f0420835025a93357385d60d29e7b7b2bfbb172951c65b8b5",
  "9515204ea4627b1637ea270f042080c965bbe7dd120ec185df981c8d0ea4f17c17b1f72cfaff9922f2cc8491fe63270f",
  "04207dd03c5edb99248efadc32cd6748d219e858d547b576eeda9cd57cbc6cfe93ac270f0420738bfcaffb6eee127f4d",
  "a12bce5477d600f1772e3d6f1748e452be118faa3077270f04206cde6f9283616a618292d66e26a502d36fe4d3cc04c1",
  "75ce8cb8d16aa183af3d270f04206b2db3f2e47f7713f384feaf847dee8e85673d725560e5a6c75b0e6f94b750c8270f",
  "0420627b986dc470d769116ae85b7eace8a1ed4a67d733109bf1416bda703145ecfe270f0420609b96e1cafd869083e3",
  "eb908e372c584cb77986b84b10b2929b7765466ccf84270f042066e5eb2c28a5d53c596197805264d9b628287671784f",
  "b76d78bb148dfb8feec7270f0420593a85fac89519f21ac31d16ed7669c1f1897d3b7228b42e3ae3338dc68184f0270f",
  "04205594a681ae3385fe02ec3dccc21e62230c1668eef868281e5c951fdf9ffe6d3d270f0420574c369aa062ed8658fa",
  "037d05832f355675468a049de6d7be1efaf2366f29d0270f042049b9652324d9714256a068a15c734dc728ba96e6d69e",
  "dd6afe00c9a40b325c19270f042045e9fa710ab15a05d18144165d62bfd8d24909b575e7979c3396504d1b440eae270f",
  "042044d4098b4679554a85892aee6881aa9a6327285fb0a8da6bac87df38325f2d89270f042040a8a012b5cf32077569",
  "a32236f1d38c8ddba7038e1559ec49e74793c481a39c270f04203d39b94c252e5e62a2ecc9afc013527fbad8a688f280",
  "6cc4ea7c0ec3495a505a270f04203aabec97a63dafdf87e56704704cf0fd6e670665f5f931f58779f3d178752449270f",
  "042039718b3edd2ebe853da8945fb9224b48993e3a638171ad3cff658c62a1515d8f270f04203f2381376b32e603dea5",
  "bcc9e8e698a6dce06cbb075e2364eaa9fa104088fcb7270f04203e96f49d6bf8aedfcc0feb500899a0c17243c90f508f",
  "681f4b5a80110172203d270f04202322e536e286cfb7fe4cba82d9ae92241354e6fc1ec9dc50ba401a375c99590c270f",
  "04201f3b77a4090552600bdcd424d04a50fa2d5c9cf1d0f24c2de9190dd2ff4491a3270f042015dd119818614281e2bf",
  "b88a4b70a31a93fc604053131379e8fca37cdc423b61270f0420070f6abe825444394a0063aa7b30fc0461046db1928f",
  "2f129a724722164f67e1270f0420ef3468e6b3c6c4d0cf22dc9209d02a634f6d6afd316ad4e9717306f046cb1713270f",
  "0420e6f58295216339301771175aec40176f19f3db3c1c0c93766d0848bff0208b30270f0420dd75b606bc355055df7e",
  "b0f9b26a6d2af16c348ccee8a41ee601f72fa917d14f270f0420d89d506e4d6230388c108cb29eaa2da25f632a843e94",
  "970e8de1ea8bab78eafb270f0420df338328bf2369edcf8d396aad4a4378a4912691b44505d1cdf2266e9fd61303270f",
  "0420deb4819b797601a4da54a6ded98d589afc4c364ee90842ec8387ffad4e5b5f4a270f0420d055e2e35eec505291ec",
  "6aa2932885dc7450e6df94a48626d46d17cd085f4eb2270f0104d8ee4b2e270f0104d8e6e87d270f0104d18d24ce270f",
  "0104d057665b270f0104d0576659270f0104d0576656270f0104d0576215270f0104cff4f728270f0104ca470e4f270f",
  "0104ca051021270f0104c75508bf270f0104c75508be270f0104c7550808270f0104c33a85d9270f0104c33a857f270f",
  "0104c33a8543270f0104c33a8532270f0104c31afee4270f0104c2ee19c7270f0104c2875464270f0104c2875021270f",
  "0104c1683a3e270f0104c0af7fc6270f0104c0a90657270f0104bf2c66f6270f0104bf2c66ce270f0104bf2c66bc270f",
  "0104bce9ee36270f0104b9f373db270f0104b9e4539c270f0104b9e45384270f0104b9d8b305270f0104b9c113d6270f",
  "0104b9b928ab270f0104b9b92868270f0104b9a5ab75270f0104b9a4a3da270f0104b9a4a355270f0104b9a2e922270f",
  "0104b9a2e919270f0104b9a2e915270f0104b9a2e914270f0104b98ed490270f0104b970f935270f0104b970f931270f",
  "0104b932c39c270f0104b86bb6c6270f0104b2d057e2270f0104b2d057d5270f0104b29d5bb8270f0104b29d5bb2270f",
  "0104b29d5bb1270f0104b280e4c3270f0104b23f7981270f0104b15d8d56270f0104b15d8d3c270f0104b0664191270f",
  "0104acee0719270f0104acecf451270f0104ac6891a6270f0104ac565b9e270f0104ac5649a0270f0104a93ace3f270f",
  "0104a93a678d270f0104a8775004270f0104a71121ac270f0104a3ac4229270f0104a161a573270f01049f4b79a3270f",
  "01049e3ac9f7270f01049dfac7cc270f0104994451da270f010499346f58270f010498ead5b1270f010498435fb8270f",
  "010497f45599270f010497f45548270f010495686e77270f0104951c944d270f0104932d29d2270f0104901fbc2a270f",
  "01049018eeb2270f01048bb48f93270f01048b1c6102270f010488f37386270f0104851261e2270f010484f3c5f0270f",
  "010484f3c5b3270f010484f3c563270f010484f3c517270f010482ff9ba3270f010482a2e9ba270f01047bc10170270f",
  "010478375545270f01047284acd7270f01046deb43f6270f01046dadc643270f01046bbd034a270f01046baecce8270f",
  "01046baaa54e270f01046a370916270f01045f5501c5270f01045ee4a839270f01045d73ac26270f01045d73ac24270f",
  "01045bc795b1270f01045bc79516270f01045bc66c29270f01045bc66c28270f01045bc66c27270f01045bc66c23270f",
  "010459b34960270f0104597dffd3270f0104597dd178270f0104597dd16a270f0104597503f2270f0104592e2ada270f",
  "010459280fde270f010459238395270f010457e51699270f010457e41840270f0104574c938f270f0104574c938c270f",
  "0104574c937f270f0104574c934f270f0104566ba862270f0104566ba84e270f0104566ba828270f010455d1f1f5270f",
  "010455d1f15d270f010455d1f157270f010455d1f156270f010454f7b4c9270f010454f2b3cc270f010454620cc4270f",
  "010454202c4c270f010454093211270f010452df517f270f010452cae653270f010452b492c0270f0104522f9ef3270f",
  "0104522f9e76270f0104522f9e66270f010451e3fa33270f010450f99308270f01044e531300270f01044e11d4f9270f",
  "01044e115d8e270f01044ddf6304270f01044ddd94cc270f01044d693ded270f01044d693de9270f01044d693d8e270f",
  "01044d693d4f270f0104483e3a6c270f0104483c26a0270f0104453d6bd7270f010442f4f346270f010442a37171270f",
  "010442a37107270f010440b13d8a270f01043e8d50a6270f01043e3cf4ae270f01043424665b270f0104342109ac270f",
  "0104339ebc58270f0104339ea9ed270f0104339ea71f270f01043206f3b7270f010430679169270f01042efafe0a270f",
  "01042e94e779270f01042e656c44270f01042e2428f2270f01042e2423f4270f01042e1ebdfb270f01042e04a27f270f",
  "01042d959ac2270f01042d8cc88c270f01042d809c1e270f01042d4f126a270f01042d3dba79270f01042d3a384f270f",
  "01042cf063d6270f01042ba7f46d270f01042b9b87d0270f01042b86b471270f01042b85ab65270f010426f2c5bd270f",
  "010426667d6c270f010426360c6f270f01042561e315270f010422d2ee43270f01041f946394270f01041f4de6d4270f",
  "01041f4d6c37270f01041f4d6c36270f01041f3aaa52270f01041f0a6124270f010405bda4fd270f010405afa2d7270f",
  "010405afa2bc270f010405afa2b9270f010405afa2b8270f010405357c78270f010405236713270f01040502493a270f",
  "0104050243be270f010402e97823270f0104023bdb36270f0104021ceae6270f010402195070270f010401754bdc270f",
));

#[rustfmt::skip]
static TESTNET_FIXED_SEEDS_V24: [u8; 232] = hex!(concat!(
  "0104cef5a73f4e1f0104894a2f0c4e1f010467d054224e1f01045cf73b3b4e1f010455d1f3394e1f010455d1f3374e1f",
  "010455d1f3344e1f010455d1f3314e1f010455d1f3304e1f010455d1f32e4e1f010455d1f3074e1f010455d1f3044e1f",
  "010455d1f3034e1f010455d1f3024e1f0104522f9eed4e1f010444437a514e1f010444437a484e1f010444437a464e1f",
  "010444437a424e1f010444437a3e4e1f010444437a334e1f010444437a2a4e1f010444437a214e1f010444437a1e4e1f",
  "010444437a174e1f01043e3cf4ae4e1f01042e17620d4e1f010422b266904e1f01041f4d6cef4e1f",
));
