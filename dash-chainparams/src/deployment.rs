//
// Copyright (c) 2026-present, The Dash Core developers
// SPDX-License-Identifier: MIT
// See the accompanying file LICENSE or https://opensource.org/license/MIT
//

//! Version-bits deployment positions.

/// Position of a version-bits deployment, Core's `DeploymentPos`.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum DeploymentPos {
    /// `testdummy`, used only for testing.
    TestDummy = 0,
    /// `evo_shares`, EvoNode shared collateral.
    EvoShares = 1,
    /// `relay_fee`: the default minimum relay fee rises in the block that has this deployment's
    /// EHF signal. Its activation changes nothing.
    RelayFee = 2,
    /// `pqai`, post-quantum hardening.
    Pqai = 3,
}

impl DeploymentPos {
    /// Core's `DeploymentPos` value.
    pub const fn index(self) -> usize {
        self as usize
    }

    /// Core's `VersionBitsDeploymentInfo` name, used by `-vbparams` and RPC.
    pub const fn name(self) -> &'static str {
        match self {
            Self::TestDummy => "testdummy",
            Self::EvoShares => "evo_shares",
            Self::RelayFee => "relay_fee",
            Self::Pqai => "pqai",
        }
    }

    /// Core's `VersionBitsDeploymentInfo` `gbt_force`.
    pub const fn gbt_force(self) -> bool {
        true
    }
}
