//! `rdash-wallet`: offline tools over the data directory of a stopped node.
//!
//! Like Core's `dash-wallet` it takes its data directory and chain from the command line and
//! reads no `dash.conf`. Commands:
//! - `info` and `dump`: Core's own, over Core's wallet files.
//! - `exportblocks`: the active chain as a linearized block file, which dashd and
//!   rdashd import with `-loadblock` (FR-IMP-05, US-IMP-09).

mod export;
pub mod import;
mod wallet;

use std::io::Write;

use dash_args::args::check_data_dir_option;
use dash_args::options::setup_chain_params_base_options;
use dash_args::paths::Product;
use dash_args::{ArgsManager, OptionsCategory, RuntimeError, help_requested, setup_help_options};
use dash_params::ChainSetup;
use dashd_chainstate::chain::{devnet_genesis_block, genesis_block};
use dashd_node::chainstate::CHAINSTATE_DIR;
use dashd_node::datadir::{lock_data_directory, refuse_core_base_dir, refuse_core_dir};
use dashd_node::{FULL_VERSION, InitFailure, PACKAGE_NAME as NODE};

use export::Export;

const PACKAGE_NAME: &str = "rdash-wallet";
const EXPORT_BLOCKS: &str = "exportblocks";

/// What goes to standard error, for exit status 1.
#[derive(Debug)]
enum Failure {
    /// A line that starts with `Error: `.
    Error(String),
    /// All of it: some texts of Core's have no such start, or no end of the line.
    Text(String),
}

// Core reports what its functions throw as a crash of the program.
impl From<RuntimeError> for Failure {
    fn from(e: RuntimeError) -> Failure {
        Failure::Error(e.0)
    }
}

impl From<std::io::Error> for Failure {
    fn from(e: std::io::Error) -> Failure {
        Failure::Error(e.to_string())
    }
}

/// Runs the tool on `argv` (the program's name first), writing to `out` (`terminal`: that is
/// one): its exit status.
pub fn main_with(argv: &[String], out: &mut dyn Write, terminal: bool) -> i32 {
    let done = run(argv, out, terminal);
    match done.and_then(|()| Ok(out.flush()?)) {
        Ok(()) => return 0,
        Err(Failure::Error(text)) => eprintln!("Error: {text}"),
        Err(Failure::Text(text)) => eprint!("{text}"),
    }
    1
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
    args.add_arg(
        "-wallet=<wallet-name>",
        "Specify wallet name",
        ALLOW_ANY,
        OptionsCategory::Options,
    );
    args.add_arg(
        "-dumpfile=<file name>",
        "When used with 'dump', writes out the records to this file.",
        ALLOW_ANY | ArgsManager::DISALLOW_NEGATION,
        OptionsCategory::Options,
    );
    args.add_command(wallet::INFO, "Get wallet info. The wallet is one of Dash Core's");
    args.add_command(
        wallet::DUMP,
        "Print out all of the wallet key-value records. The wallet is one of Dash Core's",
    );
    args.add_command(
        EXPORT_BLOCKS,
        "Write the active chain's blocks to standard output, as a file that dashd and rdashd \
         import with -loadblock. Arguments: [<first height> [<last height>]] (default: every \
         block). The node must be stopped.",
    );
}

/// Core's name for the program is in some of its texts: this one's, or what it was started as.
fn program(argv: &[String]) -> &str {
    let name = argv.first().and_then(|path| std::path::Path::new(path).file_name()?.to_str());
    name.unwrap_or(PACKAGE_NAME)
}

// Core: bitcoin-wallet.cpp WalletAppInit and main
fn run(argv: &[String], out: &mut dyn Write, terminal: bool) -> Result<(), Failure> {
    let args = ArgsManager::new();
    setup_args(&args);
    args.parse_parameters(argv)
        .map_err(|e| Failure::Text(format!("Error parsing command line arguments: {e}\n")))?;
    let version = format!("{PACKAGE_NAME} version {FULL_VERSION}\n");
    if args.is_arg_set("-version") {
        return Ok(out.write_all(version.as_bytes())?);
    }
    if argv.len() < 2 || help_requested(&args) {
        let usage = format!(
            "{version}\nUsage:  {PACKAGE_NAME} [options] <command> [arguments]\n\n{}",
            args.get_help_message()?
        );
        out.write_all(usage.as_bytes())?;
        return if argv.len() < 2 {
            Err(Failure::Error("too few parameters".to_owned()))
        } else {
            Ok(())
        };
    }
    if !check_data_dir_option(&args)? {
        let dir = args.get_arg("-datadir", "")?;
        return Err(Failure::Error(format!("Specified data directory \"{dir}\" does not exist.")));
    }
    let params = dashd_node::init::select_params(&args, &args.get_chain_name()?)?.chain;
    let Some(command) = args.get_command() else {
        let program = program(argv);
        return Err(Failure::Text(format!(
            "No method provided. Run `{program} -help` for valid methods.\n"
        )));
    };
    let name = command.command.as_str();
    if name != EXPORT_BLOCKS && !command.args.is_empty() {
        return Err(Failure::Error(format!(
            "Additional arguments provided ({}). Methods do not take arguments. Please refer to \
             `-help`.",
            command.args.join(", ")
        )));
    }
    if name != wallet::DUMP && args.is_arg_set("-dumpfile") {
        return Err(Failure::Text(
            "The -dumpfile option can only be used with the \"dump\" and \"createfromdump\" \
             commands.\n"
                .to_owned(),
        ));
    }
    match name {
        EXPORT_BLOCKS if terminal => Err(Failure::Error(format!(
            "{EXPORT_BLOCKS} writes blocks to standard output; redirect it to a file"
        ))),
        EXPORT_BLOCKS => export_blocks(&args, &params, &command.args, out).map_err(Failure::Error),
        _ => wallet::run(name, &args, &params, out),
    }
}

/// A block height argument.
fn height(arg: &str) -> Result<u32, String> {
    arg.parse().map_err(|_| format!("Invalid height '{arg}'"))
}

fn export_blocks(
    args: &ArgsManager,
    params: &ChainSetup,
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
        first_blocks: std::iter::once(genesis_block(params))
            .chain(devnet_genesis_block(params))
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
            match refusal {
                Failure::Error(text) => text,
                Failure::Text(text) => panic!("{text}"),
            }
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
