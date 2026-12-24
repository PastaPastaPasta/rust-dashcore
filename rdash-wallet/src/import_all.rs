//! `import-core` of every wallet that a data directory of Dash Core's has (US-NODE-18).

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};

use dash_args::args::ReadConfigError;
use dash_args::options::Program;
use dash_args::{ArgsManager, chain};
use dash_coreimport::wallet::{file_of, find::find};
use dash_params::ChainSetup;

use crate::import::{INTERRUPTED, Importer, Secrets};

/// Imports the wallets one after the other, and goes on when one fails.
pub(crate) fn run(
    dir: &Path,
    conf: Option<&Path>,
    args: &ArgsManager,
    params: &ChainSetup,
    out: &mut dyn Write,
) -> Result<(), String> {
    let source = Source::read(dir, conf, args)?;
    let (wallets, mut failed) = source.wallets(params.message_start);
    if wallets.is_empty() && failed.is_empty() {
        return Err(format!("there is no wallet in {}", source.wallet_dir.display()));
    }
    let mut importer = Importer::new(args, params)?;
    let mut say = |text: String| out.write_all(text.as_bytes()).map_err(|e| e.to_string());
    let mut done = Vec::new();
    let mut interrupted = false;
    for Wallet {
        name,
        path,
    } in &wallets
    {
        let result = if interrupted {
            Err(INTERRUPTED.to_owned())
        } else {
            let mut report = Vec::new();
            let result = importer
                .check_free(name)
                .and_then(|()| importer.core(name, path, Secrets::of(name), &mut report));
            say(String::from_utf8_lossy(&report).into_owned())?;
            result
        };
        match result {
            Ok(()) => done.push(name),
            Err(why) => {
                interrupted = why == INTERRUPTED;
                say(format!("Wallet \"{name}\" is not imported: {why}\n"))?;
                failed.push(format!("wallet \"{name}\" ({}): {why}", path.display()));
            }
        }
        say("\n".to_owned())?;
    }
    say(format!("Imported {} of {} wallets of {}.\n", done.len(), wallets.len(), dir.display()))?;
    for name in &done {
        say(format!("  imported: wallet \"{name}\"\n"))?;
    }
    for failure in &failed {
        say(format!("  not imported: {failure}\n"))?;
    }
    if failed.is_empty() {
        return Ok(());
    }
    Err("not every wallet is imported; the list above says which and why".to_owned())
}

struct Wallet {
    /// The new one's.
    name: String,
    /// The old one's.
    path: PathBuf,
}

/// Where a Dash Core has its wallets.
struct Source {
    wallet_dir: PathBuf,
    /// The wallets that its settings name.
    named: Vec<String>,
}

impl Source {
    /// Reads the settings of the Dash Core whose data directory is `dir`, on the network of
    /// `ours`, as it does itself.
    fn read(dir: &Path, conf: Option<&Path>, ours: &ArgsManager) -> Result<Self, String> {
        let text = |e: dash_args::RuntimeError| e.0;
        let subdir = ours.base_params().data_dir().to_owned();
        let net = dir.join(&subdir);
        if !["blocks", "chainstate", "wallets"].iter().any(|name| net.join(name).is_dir()) {
            return Err(format!(
                "{} is no data directory of Dash Core. To import one wallet, name the new one \
                 with -wallet=<name>",
                net.display()
            ));
        }
        let mut settings = read_config(dir, conf, None)?;
        if settings.base_params().data_dir() != subdir {
            if settings.get_chain_name().map_err(text)? != chain::MAIN {
                return Err(format!(
                    "{} is for another network. Give this command the option for it, such as \
                     -testnet",
                    settings.get_config_file_path().display()
                ));
            }
            // It was an option of the program.
            let network = match ours.get_chain_name().map_err(text)?.as_str() {
                chain::DEVNET => format!("-devnet={}", ours.get_arg("-devnet", "").map_err(text)?),
                name => format!("-chain={name}"),
            };
            settings = read_config(dir, conf, Some(network))?;
        }
        if settings.settings_enabled().map_err(text)? {
            let mut errors = Vec::new();
            if !settings.read_settings_file(Some(&mut errors)).map_err(text)? {
                return Err(errors.join("; "));
            }
        }
        Ok(Self {
            wallet_dir: wallet_dir(&settings, &net)?,
            named: settings.get_args("-wallet").map_err(text)?,
        })
    }

    /// The wallets, each once, and what is missing.
    fn wallets(&self, message_start: [u8; 4]) -> (Vec<Wallet>, Vec<String>) {
        let found = find(&self.wallet_dir, message_start);
        let mut missing: Vec<_> =
            found.unread.iter().map(|(path, e)| format!("{}: {e}", path.display())).collect();
        let mut seen = HashSet::new();
        let mut wallets = Vec::new();
        for name in found.wallets.into_iter().chain(self.named.iter().map(PathBuf::from)) {
            // `join` would end the path of the unnamed one with a separator.
            let path = match name.as_os_str().is_empty() {
                true => self.wallet_dir.clone(),
                false => self.wallet_dir.join(&name),
            };
            match std::fs::canonicalize(file_of(&path)) {
                Ok(file) if !seen.insert(file) => {}
                Ok(_) => wallets.push(Wallet {
                    name: new_name(&name),
                    path,
                }),
                // Core goes on without a wallet of its settings that is not there.
                Err(e) => missing.push(format!("wallet \"{}\": {e}", name.display())),
            }
        }
        (wallets, missing)
    }
}

/// The name in the wallet directory. A wallet that is elsewhere has the name of its directory.
fn new_name(name: &Path) -> String {
    let inside = crate::import::inside(&name.to_string_lossy()).is_ok();
    let name = match name.file_name() {
        Some(last) if !inside => Path::new(last),
        _ => name,
    };
    name.to_string_lossy().into_owned()
}

/// The settings of dashd's command line and `dash.conf`.
fn read_config(
    dir: &Path,
    conf: Option<&Path>,
    network: Option<String>,
) -> Result<ArgsManager, String> {
    let args = ArgsManager::new();
    Program::Dashd.setup_args(&args);
    let path = |path: &Path| {
        let path = std::path::absolute(path).map_err(|e| format!("{}: {e}", path.display()))?;
        path.into_os_string()
            .into_string()
            .map_err(|path| format!("{}: the name is not UTF-8", Path::new(&path).display()))
    };
    let mut argv = vec!["dashd".to_owned(), format!("-datadir={}", path(dir)?)];
    if let Some(conf) = conf {
        argv.push(format!("-conf={}", path(conf)?));
    }
    argv.extend(network);
    args.parse_parameters(&argv)?;
    args.read_config_files(true).map_err(|e| match e {
        ReadConfigError::Failed(text) => text,
        ReadConfigError::Exception(e) => e.0,
    })?;
    let chain = args.get_chain_name().map_err(|e| e.0)?;
    args.select_base_params(&chain).map_err(|e| e.0)?;
    Ok(args)
}

// Core: wallet/walletutil.cpp:11 GetWalletDir, wallet/load.cpp:33-51
fn wallet_dir(settings: &ArgsManager, net: &Path) -> Result<PathBuf, String> {
    if settings.is_arg_set("-walletdir") {
        let dir = settings.get_path_arg("-walletdir", Path::new("")).map_err(|e| e.0)?;
        if !dir.is_absolute() || !dir.is_dir() {
            return Err(format!(
                "the walletdir of its settings is no directory: {}",
                dir.display()
            ));
        }
        return Ok(dir);
    }
    let wallets = net.join("wallets");
    Ok(if wallets.is_dir() {
        wallets
    } else {
        net.to_owned()
    })
}
