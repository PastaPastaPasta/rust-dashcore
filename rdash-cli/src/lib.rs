//! `rdash-cli`: a byte-compatible port of Dash Core v24's `dash-cli` (src/bitcoin-cli.cpp at
//! v24.0.0-rc.3).
//!
//! Options and configuration come from `dash-args`; the RPC parameter conversion table from
//! `dash-rpc-spec`. `rdash-cli tx` and `rdash-cli util` are Core's `dash-tx` and `dash-util`
//! (AR4). See `PORTING.md` for the mapping to Core's code and what is not ported.
//!
//! Byte-for-byte parity with the stock `dash-cli` is shown by the XCLI differential test
//! (`tests/xcli`). It is proven on Linux only: other Unix systems run a portable subset and list
//! the rest as an ignored test with the reason, and the test is not built on other platforms.

pub mod cli;
pub mod convert;
pub mod handlers;
pub mod http;
pub mod json;
pub mod stdin;
pub mod tx;
pub mod util;

pub use cli::{CliError, main_with, non_utf8_argument_message};

/// The program's name, where Core's texts have `PACKAGE_NAME`.
pub const PACKAGE_NAME: &str = "rdash-cli";
/// Core's `FormatFullVersion()` for this build, as `rdashd -version` has it.
pub const CLIENT_VERSION: &str = concat!("v", env!("CARGO_PKG_VERSION"));

/// The Dash Core release whose dash-cli this is: the pinned tag without its `-rc.N`, which a newer
/// tag would leave behind.
pub fn core_release() -> &'static str {
    let tag = dash_rpc_spec::CORE_VERSION;
    tag.split_once("-rc").map_or(tag, |(release, _)| release)
}

/// Core: `COPYRIGHT_YEAR` of that release.
pub const COPYRIGHT_YEAR: u32 = 2026;
