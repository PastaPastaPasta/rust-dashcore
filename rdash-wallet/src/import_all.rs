//! `import-core` of every wallet that a data directory of Dash Core's has (US-NODE-18).

use std::collections::HashSet;
use std::io::{ErrorKind, Write};
use std::path::{Component, Path, PathBuf};

use dash_args::args::ReadConfigError;
use dash_args::options::Program;
use dash_args::{ArgsManager, chain};
use dash_coreimport::wallet::{Source as Records, file_of, find::find, read_file};
use dash_params::ChainSetup;

use crate::import::{INTERRUPTED, Importer, Screen, Secrets};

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
    let ours = crate::own_data_dir(args)?;
    let theirs = wallets.iter().map(|wallet| wallet.path.as_path()).filter(|path| path.is_dir());
    refuse_inside(&ours, [dir, &source.wallet_dir].into_iter().chain(theirs))?;
    let mut importer = Importer::new(args, params)?;
    let mut say = |text: String| out.write_all(text.as_bytes()).map_err(|e| e.to_string());
    let mut done = Vec::new();
    let mut interrupted = false;
    let mut screen = Screen::default();
    let count = wallets.len();
    for (index, wallet) in wallets.into_iter().enumerate() {
        let Wallet {
            name,
            path,
            ready,
        } = wallet;
        // What was typed since the last prompt is not for this wallet.
        interrupted |= screen.get().is_some_and(|hidden| hidden.drop_typed().unwrap_or(false));
        // What is typed between two prompts does not show either. The last wallet ends that before it
        // is written, as one that is imported by itself does.
        let screen = match index + 1 == count {
            true => std::mem::take(&mut screen),
            false => screen.clone(),
        };
        let records = |file: &Path| read_file(file).map(Records::Records);
        let mut report = Vec::new();
        let result = match ready {
            Ok(()) if interrupted => Err(INTERRUPTED.to_owned()),
            ready => ready.and_then(|()| importer.check_free(&name)).and_then(|()| {
                let secrets = Secrets::of(&name, screen);
                importer.core(&name, &path, records, secrets, &mut report)
            }),
        };
        say(String::from_utf8_lossy(&report).into_owned())?;
        match result {
            Ok(()) => done.push(name),
            Err(why) => {
                interrupted |= why == INTERRUPTED;
                say(format!("Wallet \"{name}\" failed: {why}\n"))?;
                failed.push(format!("wallet \"{name}\" ({}): {why}", shown(&path)));
            }
        }
        say("\n".to_owned())?;
    }
    say(format!("Imported {} of {} wallets of {}.\n", done.len(), count, dir.display()))?;
    for name in &done {
        say(format!("  imported: wallet \"{name}\"\n"))?;
    }
    for failure in &failed {
        say(format!("  failed: {failure}\n"))?;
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
    /// Or why it cannot be imported.
    ready: Result<(), String>,
}

/// Where a Dash Core has its wallets.
struct Source {
    wallet_dir: PathBuf,
    /// Without one of its own it is the data directory.
    is_data_dir: bool,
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
        let first = read_config(dir, conf, None);
        let settings = match first {
            Ok(settings) if settings.base_params().data_dir() == subdir => settings,
            Ok(settings) if settings.get_chain_name().map_err(text)? != chain::MAIN => {
                return Err(format!(
                    "{} is for another network. Give this command the option for it, such as \
                     -testnet",
                    settings.get_config_file_path().display()
                ));
            }
            // The network was an option of the program. Mainnet's settings can be of no use.
            first => {
                let network = match ours.get_chain_name().map_err(text)?.as_str() {
                    chain::DEVNET => {
                        format!("-devnet={}", ours.get_arg("-devnet", "").map_err(text)?)
                    }
                    name => format!("-chain={name}"),
                };
                read_config(dir, conf, Some(network)).map_err(|e| first.err().unwrap_or(e))?
            }
        };
        // Core deletes an empty file of settings when it reads one, and so does our reader.
        let file = settings.get_settings_path(false, false).map_err(text)?;
        if file.is_some_and(|file| {
            std::fs::metadata(file).is_ok_and(|of| of.is_file() && of.len() > 0)
        }) {
            let mut errors = Vec::new();
            if !settings.read_settings_file(Some(&mut errors)).map_err(text)? {
                return Err(errors.join("; "));
            }
        }
        let wallet_dir = wallet_dir(&settings, &net)?;
        let real =
            |dir: &Path| std::fs::canonicalize(dir).map_err(|e| format!("{}: {e}", dir.display()));
        Ok(Self {
            is_data_dir: real(&wallet_dir)? == real(dir)?,
            wallet_dir,
            named: settings.get_args("-wallet").map_err(text)?,
        })
    }

    /// The wallets, each once, and what could not be read.
    fn wallets(&self, message_start: [u8; 4]) -> (Vec<Wallet>, Vec<String>) {
        let found = find(&self.wallet_dir, message_start, self.is_data_dir);
        let (mut files, mut names) = (HashSet::new(), HashSet::new());
        let mut wallets = Vec::new();
        for name in found.wallets.into_iter().chain(self.named.iter().map(PathBuf::from)) {
            // `join` would end the path of the unnamed one with a separator.
            let path = match name.as_os_str().is_empty() {
                true => self.wallet_dir.clone(),
                false => self.wallet_dir.join(&name),
            };
            // Core goes on without a wallet of its settings that is not there.
            let file = std::fs::canonicalize(file_of(&path));
            if !files.insert(file.as_ref().map_or_else(|_| path.clone(), PathBuf::clone)) {
                continue;
            }
            let new = new_name(&name);
            let ready = match (file, &new) {
                (Err(e), _) => Err(e.to_string()),
                (_, None) => Err("it needs a name: import it by itself".to_owned()),
                _ if path.to_string_lossy().contains(char::is_control) => {
                    Err("its path has a control character: import it by itself".to_owned())
                }
                (_, Some(new)) if !names.insert(new.clone()) => {
                    Err("another wallet has this name here: import it by itself".to_owned())
                }
                _ => Ok(()),
            };
            wallets.push(Wallet {
                name: shown(Path::new(&new.unwrap_or_else(|| name.to_string_lossy().into_owned()))),
                path,
                ready,
            });
        }
        // One that the settings name too is told of as a wallet.
        let named = |path: &Path| wallets.iter().any(|wallet| file_of(&wallet.path) == path);
        let unread = found.unread.iter().filter(|(path, _)| !named(path));
        let unread = unread.map(|(path, e)| format!("{}: {e}", shown(path))).collect();
        (wallets, unread)
    }
}

/// The name in the wallet directory. A wallet that is elsewhere has the name of its directory, if
/// that has one.
fn new_name(name: &Path) -> Option<String> {
    // As the node tells it: without a `.` or a separator at the end.
    let name: PathBuf = name.components().collect();
    let text = name.to_string_lossy();
    if crate::import::inside(&text).is_ok() {
        return Some(text.into_owned());
    }
    Some(name.file_name()?.to_string_lossy().into_owned())
}

/// A name of the source as text that cannot do anything to a terminal.
fn shown(path: &Path) -> String {
    let mut text = String::new();
    for c in path.to_string_lossy().chars() {
        match c.is_control() {
            true => text.extend(c.escape_default()),
            false => text.push(c),
        }
    }
    text
}

/// Refuses a data directory for the new wallets that is in one of `sources`, which are only read.
fn refuse_inside<'a>(ours: &Path, sources: impl Iterator<Item = &'a Path>) -> Result<(), String> {
    let ours = [real_path(ours)?, real_path(&ours.join("wallets"))?];
    for source in sources {
        let real = real_path(source)?;
        if let Some(ours) = ours.iter().find(|ours| ours.starts_with(&real)) {
            return Err(format!(
                "{} is in {}, which this command only reads. Choose another -datadir",
                ours.display(),
                source.display()
            ));
        }
    }
    Ok(())
}

/// Without links, for a path whose end may not be there yet.
fn real_path(path: &Path) -> Result<PathBuf, String> {
    let error = |e| format!("{}: {e}", path.display());
    let whole = std::path::absolute(path).map_err(error)?;
    for there in whole.ancestors() {
        let missing = whole.strip_prefix(there).expect("is an ancestor");
        match std::fs::canonicalize(there) {
            Ok(_) if missing.components().any(|part| part == Component::ParentDir) => break,
            // `join` would end the path with a separator.
            Ok(real) if missing.as_os_str().is_empty() => return Ok(real),
            Ok(real) => return Ok(real.join(missing)),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(error(e)),
        }
    }
    Err(format!("{}: there is no such directory", path.display()))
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
    // Core goes on without a file that it cannot read, and here a wallet would be left out.
    let conf = conf.map_or_else(|| dir.join("dash.conf"), Path::to_owned);
    if conf.symlink_metadata().is_ok() {
        std::fs::File::open(&conf)
            .and_then(|mut file| std::io::copy(&mut file, &mut std::io::sink()))
            .map_err(|e| format!("{}: {e}", conf.display()))?;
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
