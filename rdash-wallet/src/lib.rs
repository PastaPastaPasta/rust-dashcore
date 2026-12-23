//! `rdash-wallet`: offline tools over a stopped rdashd's data directory.
//!
//! Like Core's `dash-wallet` it takes its data directory and chain from the command line and
//! reads no `dash.conf`. Commands:
//! - `exportblocks`: the active chain as a linearized block file, which dashd and
//!   rdashd import with `-loadblock` (FR-IMP-05, US-IMP-09).

mod export;

use std::io::Write;

use dash_args::args::check_data_dir_option;
use dash_args::options::setup_chain_params_base_options;
use dash_args::paths::Product;
use dash_args::{ArgsManager, OptionsCategory, help_requested, setup_help_options};
use dashd_chainstate::chain::{devnet_genesis_block, genesis_block};
use dashd_node::chainstate::CHAINSTATE_DIR;
use dashd_node::datadir::{lock_data_directory, refuse_core_base_dir, refuse_core_dir};
use dashd_node::{FULL_VERSION, InitFailure, PACKAGE_NAME as NODE};

use export::Export;

const PACKAGE_NAME: &str = "rdash-wallet";
const EXPORT_BLOCKS: &str = "exportblocks";

/// Runs the tool on `argv` (the program's name first), writing to `out` (`terminal`: that is
/// one): its exit status.
pub fn main_with(argv: &[String], out: &mut dyn Write, terminal: bool) -> i32 {
    let done = run(argv, out, terminal);
    match done.and_then(|()| out.flush().map_err(|e| e.to_string())) {
        Ok(()) => 0,
        Err(text) => {
            eprintln!("Error: {text}");
            1
        }
    }
}

fn setup_args(args: &ArgsManager) {
    const ALLOW_ANY: u32 = ArgsManager::ALLOW_ANY;
    args.set_product(Product::RDashCore);
    setup_help_options(args);
    setup_chain_params_base_options(args);
    args.add_arg("-version", "Print version and exit", ALLOW_ANY, OptionsCategory::Options);
    args.add_arg("-datadir=<dir>", "Specify data directory", ALLOW_ANY, OptionsCategory::Options);
    args.add_arg(
        "-blocksdir=<dir>",
        "Specify the directory that holds the node's blocks subdirectory (default: <datadir>)",
        ALLOW_ANY,
        OptionsCategory::Options,
    );
    args.add_command(
        EXPORT_BLOCKS,
        "Write the active chain's blocks to standard output, as a file that dashd and rdashd \
         import with -loadblock. Arguments: [<first height> [<last height>]] (default: every \
         block). The node must be stopped.",
    );
}

fn run(argv: &[String], out: &mut dyn Write, terminal: bool) -> Result<(), String> {
    let args = ArgsManager::new();
    setup_args(&args);
    args.parse_parameters(argv)
        .map_err(|e| format!("Error parsing command line arguments: {e}"))?;
    let version = format!("{PACKAGE_NAME} version {FULL_VERSION}\n");
    if args.is_arg_set("-version") {
        return out.write_all(version.as_bytes()).map_err(|e| e.to_string());
    }
    let command = args.get_command();
    if help_requested(&args) || command.is_none() {
        let usage = format!(
            "{version}\nUsage:  {PACKAGE_NAME} [options] <command> [arguments]\n\n{}",
            args.get_help_message().map_err(|e| e.0)?
        );
        return if help_requested(&args) {
            out.write_all(usage.as_bytes()).map_err(|e| e.to_string())
        } else {
            Err(format!("No command given.\n{usage}"))
        };
    }
    let command = command.expect("checked above");
    // Core: bitcoin-wallet.cpp WalletAppInit
    if !check_data_dir_option(&args).map_err(|e| e.0)? {
        let dir = args.get_arg("-datadir", "").map_err(|e| e.0)?;
        return Err(format!("Specified data directory \"{dir}\" does not exist."));
    }
    match command.command.as_str() {
        EXPORT_BLOCKS if terminal => {
            Err(format!("{EXPORT_BLOCKS} writes blocks to standard output; redirect it to a file"))
        }
        EXPORT_BLOCKS => export_blocks(&args, &command.args, out),
        other => Err(format!("Invalid command '{other}'")),
    }
}

/// A block height argument.
fn height(arg: &str) -> Result<u32, String> {
    arg.parse().map_err(|_| format!("Invalid height '{arg}'"))
}

fn export_blocks(
    args: &ArgsManager,
    operands: &[String],
    out: &mut dyn Write,
) -> Result<(), String> {
    let (first, last) = match operands {
        [] => (0, None),
        [first] => (height(first)?, None),
        [first, last] => (height(first)?, Some(height(last)?)),
        _ => return Err(format!("{EXPORT_BLOCKS} takes [<first height> [<last height>]]")),
    };
    let text = |e| match e {
        InitFailure::Error(e) | InitFailure::Exception(e) => e,
        InitFailure::Reported => "Cannot use the data directory".to_owned(),
    };
    let chain = args.get_chain_name().map_err(|e| e.0)?;
    let params = dashd_node::init::select_params(args, &chain).map_err(|e| e.0)?.chain;
    let net = args.get_data_dir_net().map_err(|e| e.0)?;
    // As the node does, before the lock file is written.
    refuse_core_base_dir(args).map_err(text)?;
    refuse_core_dir(&net)?;
    refuse_core_dir(&args.get_data_dir_base().map_err(|e| e.0)?.join("regtest"))?;
    let chainstate = net.join(CHAINSTATE_DIR);
    if !chainstate.join("CURRENT").is_file() {
        return Err(format!("{} holds no {NODE} chainstate", net.display()));
    }
    let _lock = lock_data_directory(args, false).map_err(text)?;
    // The node's own `get_blocks_dir_path` creates the directory.
    let base = args.get_data_dir_base().map_err(|e| e.0)?;
    let base = args.get_path_arg("-blocksdir", &base).map_err(|e| e.0)?;
    let blocks = base.join(args.base_params().data_dir()).join("blocks");
    if !blocks.is_dir() {
        return Err(format!("The blocks directory {} does not exist", blocks.display()));
    }
    let export = Export {
        chainstate,
        blocks,
        message_start: params.message_start,
        first_blocks: std::iter::once(genesis_block(&params))
            .chain(devnet_genesis_block(&params))
            .map(|block| block.hash())
            .collect(),
        first,
        last,
    };
    // Progress for the user: a closed standard error doesn't fail the export.
    let say = |text: String| drop(writeln!(std::io::stderr(), "{text}"));
    let done = export
        .write_to(out, &mut |height| say(format!("Exported blocks up to height {height}...")))
        .map_err(|e| e.to_string())?;
    say(format!(
        "Exported {} blocks, heights {} to {} ({}), {} bytes",
        done.last - done.first + 1,
        done.first,
        done.last,
        done.last_hash,
        done.bytes
    ));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_export_without_a_chainstate_or_to_a_terminal_is_refused() {
        let home = tempfile::tempdir().unwrap();
        let refusal = |net: &str, terminal| {
            let datadir = format!("-datadir={}", home.path().display());
            let argv = ["rdash-wallet", net, &datadir, "exportblocks"].map(str::to_owned);
            let mut out = Vec::new();
            let refusal = run(&argv, &mut out, terminal).unwrap_err();
            assert!(out.is_empty());
            refusal
        };
        assert!(refusal("-testnet", true).contains("redirect"));
        assert!(refusal("-testnet", false).ends_with("holds no rdashd chainstate"));
        // Core's regtest directory beside a chainstate of the chosen chain's: refused unlocked.
        std::fs::create_dir_all(home.path().join("testnet3/chainstate")).unwrap();
        std::fs::write(home.path().join("testnet3/chainstate/CURRENT"), b"").unwrap();
        std::fs::create_dir_all(home.path().join("regtest/evodb")).unwrap();
        for net in ["-testnet", "-regtest"] {
            assert!(refusal(net, false).contains("holds a Dash Core data directory"), "{net}");
        }
        assert!(!home.path().join("testnet3/.lock").exists());
    }
}
