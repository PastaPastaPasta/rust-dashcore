//! `-spvwallet=<file>`: one wallet, read once at init and never written. The file's first line
//! that is not a comment is an account-level BIP44 xpub, or on regtest a BIP39 mnemonic; a
//! `birth=<height>` line may follow. On regtest it may also be a key-wallet file.

use std::path::{Component, Path, PathBuf};
use std::str::FromStr as _;

use dash_args::ArgsManager;
use dash_params::{ChainSetup, Network};
use dashd_node::InitFailure;
use key_wallet::ExtendedPubKey;
use key_wallet::wallet::initialization::WalletAccountCreationOptions;
use zeroize::Zeroizing;

use super::{Wallets, error};

/// Directories of the network's data directory that hold no `-spvwallet` file.
const NOT_IN: [&str; 3] = ["spv", "wallets", "backups"];

#[derive(Debug)]
pub struct SpvWallet {
    pub path: PathBuf,
    /// Zero when the file gives none: unknown.
    pub birth: u32,
}

/// Loads `-spvwallet`'s file into `wallets`, if one is given.
pub fn load(
    args: &ArgsManager,
    chain: &ChainSetup,
    spv_dir: &Path,
    wallets: &mut Wallets,
) -> Result<Option<SpvWallet>, InitFailure> {
    if !args.is_arg_set("-spvwallet") || args.is_arg_negated("-spvwallet") {
        return Ok(None);
    }
    let net = spv_dir.parent().expect("spv/ is in the network's directory");
    let path = net.join(args.get_arg("-spvwallet", "")?);
    refuse_dirs(&path, net)?;
    let fail = |text: String| error(format!("-spvwallet {}: {text}", path.display()));
    let bytes = Zeroizing::new(std::fs::read(&path).map_err(|e| fail(e.to_string()))?);
    let contents = parse(&bytes).map_err(fail)?;
    let id = chain.network.network_id();

    if let Contents::Xpub(line, _) = &contents {
        // `import_bip44_account_xpub` checks this too; the text here names the node's chain.
        let key = ExtendedPubKey::from_str(line).map_err(|e| fail(e.to_string()))?;
        let mainnet_key = key.network == key_wallet::Network::Mainnet;
        if mainnet_key != (chain.network == Network::Main) {
            let kind = if mainnet_key {
                "mainnet (xpub)"
            } else {
                "test-chain (tpub)"
            };
            return Err(error(format!(
                "-spvwallet {} holds a {kind} key; the node runs on {id}.",
                path.display()
            )));
        }
    } else {
        if chain.network != Network::Regtest {
            return Err(error(format!("-spvwallet with keys is not supported on {id} chain.")));
        }
        refuse_shared(&path)?;
    }

    let (imported, birth) = match contents {
        Contents::Xpub(line, birth) => (wallets.import_bip44_account_xpub(line, birth), birth),
        Contents::Mnemonic(line, birth) => {
            let accounts = WalletAccountCreationOptions::Default;
            (wallets.create_wallet_from_mnemonic(line, birth, accounts), birth)
        }
        Contents::Bytes => (wallets.import_wallet_from_bytes(&bytes, 0), 0),
    };
    let wallet_id = imported.map_err(|e| fail(e.to_string()))?;
    let network = wallets.get_wallet(&wallet_id).expect("imported").network;
    if network != super::config::client_network(chain.network) {
        return Err(fail(format!("the wallet is for {network}")));
    }
    Ok(Some(SpvWallet {
        path,
        birth,
    }))
}

/// Refuses a path in a directory the node or the full node's wallets own, as written or through
/// links.
fn refuse_dirs(path: &Path, net: &Path) -> Result<(), InitFailure> {
    let real = path.canonicalize();
    for name in NOT_IN {
        let dir = net.join(name);
        let linked = match (&real, dir.canonicalize()) {
            (Ok(real), Ok(dir)) => real.starts_with(dir),
            _ => false,
        };
        if linked || lexical(path).starts_with(lexical(&dir)) {
            return Err(error(format!("-spvwallet must not point into {}.", dir.display())));
        }
    }
    Ok(())
}

/// `path` without `.` and `..`.
fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            part => out.push(part),
        }
    }
    out
}

/// Refuses a file with keys that other users may read.
fn refuse_shared(path: &Path) -> Result<(), InitFailure> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(path).map_err(|e| error(e.to_string()))?.permissions().mode();
        if mode & 0o044 != 0 {
            return Err(error(format!("{} is readable by other users", path.display())));
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum Contents<'a> {
    Xpub(&'a str, u32),
    Mnemonic(&'a str, u32),
    /// The whole file is `Wallet::to_bytes` output.
    Bytes,
}

/// The file's kind and birth height. No error quotes the file: a line may hold keys.
fn parse(bytes: &[u8]) -> Result<Contents<'_>, String> {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Ok(Contents::Bytes);
    };
    let lines = text.lines().enumerate().map(|(i, line)| (i + 1, line.trim()));
    let mut lines = lines.filter(|(_, line)| !line.is_empty() && !line.starts_with('#'));
    let (_, key) = lines.next().ok_or("the file holds no key")?;
    let mut birth = None;
    for (n, line) in lines {
        let height =
            line.strip_prefix("birth=").ok_or(format!("line {n} is not birth=<height>"))?;
        let height = height.parse().map_err(|_| format!("line {n} is not a block height"))?;
        if birth.replace(height).is_some() {
            return Err(format!("line {n} is a second birth height"));
        }
    }
    let birth = birth.unwrap_or(0);
    if key.contains(char::is_whitespace) {
        Ok(Contents::Mnemonic(key, birth))
    } else {
        Ok(Contents::Xpub(key, birth))
    }
}

#[cfg(test)]
mod tests {
    use dash_params::ChainParamsBuilder;
    use dashd_node::init::setup_server_args;
    use key_wallet::wallet::managed_wallet_info::transaction_building::AccountTypePreference;

    use super::*;

    /// `m/44'/1'/0'` of [`MNEMONIC`], and its master key.
    const TPUB: &str = "tpubDC5FSnBiZDMmhiuCmWAYsLwgLYrrT9rAqvTySfuCCrgsWz8wxMXUS9Tb9iVMvcRbvFcAHGkMD5Kx8koh4GquNGNTfohfk7pgjhaPCdXpoba";
    const MASTER: &str = "tpubD6NzVbkrYhZ4XYa9MoLt4BiMZ4gkt2faZ4BcmKu2a9te4LDpQmvEz2L2yDERivHxFPnxXXhqDRkUNnQCpZggCyEZLBktV7VaSmwayqMJy1s";
    const MNEMONIC: &str = "abandon abandon abandon abandon abandon abandon abandon abandon \
        abandon abandon abandon about";

    /// Loads `file` on regtest, whose wallet's first receive address it gives.
    fn first_address(file: &[u8]) -> Result<String, String> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("w");
        std::fs::write(&path, file).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let args = ArgsManager::new();
        setup_server_args(&args);
        args.parse_parameters(&["rdashd", "-spvwallet=w"].map(str::to_owned)).unwrap();
        let chain =
            ChainParamsBuilder::new(Network::Regtest, dash_params::Release::V24_0).build().unwrap();
        let mut wallets = Wallets::new(key_wallet::Network::Regtest);
        match load(&args, &chain, &dir.path().join("spv"), &mut wallets) {
            Ok(wallet) => assert_eq!(wallet.expect("one is given").path, path),
            Err(InitFailure::Error(text)) => {
                return Err(text.replace(&path.display().to_string(), "w"));
            }
            Err(other) => panic!("{other:?}"),
        }
        let id = *wallets.get_all_wallets().keys().next().unwrap();
        let bip44 = AccountTypePreference::BIP44;
        Ok(wallets.next_receive_address(&id, 0, bip44, false).unwrap().to_string())
    }

    /// The three kinds of file for one mnemonic give one address; a key that is no BIP44 account 0
    /// is refused.
    #[test]
    fn each_kind_gives_the_same_address() {
        let address = first_address(TPUB.as_bytes()).unwrap();
        assert_eq!(first_address(MNEMONIC.as_bytes()).as_ref(), Ok(&address));
        let mut wallets = Wallets::new(key_wallet::Network::Regtest);
        let accounts = WalletAccountCreationOptions::Default;
        let id = wallets.create_wallet_from_mnemonic(MNEMONIC, 0, accounts).unwrap();
        let bytes = wallets.get_wallet(&id).unwrap().to_bytes().unwrap();
        assert_eq!(first_address(&bytes).as_ref(), Ok(&address));

        let mut wallets = Wallets::new(key_wallet::Network::Testnet);
        let accounts = WalletAccountCreationOptions::Default;
        let id = wallets.create_wallet_from_mnemonic(MNEMONIC, 0, accounts).unwrap();
        let bytes = wallets.get_wallet(&id).unwrap().to_bytes().unwrap();
        assert!(first_address(&bytes).unwrap_err().contains("the wallet is for "));
        let text = first_address(MASTER.as_bytes()).unwrap_err();
        assert!(text.contains("not an account-level BIP44 account-0 xpub"), "{text}");
    }

    #[test]
    fn parses_each_kind() {
        let xpub = "tpubD";
        for text in
            ["tpubD", "tpubD\n", "  tpubD \t\r\n\r\n", "# a comment\r\n\r\ntpubD\r\n# another\r\n"]
        {
            assert_eq!(parse(text.as_bytes()), Ok(Contents::Xpub(xpub, 0)), "{text:?}");
        }
        let text = "abandon ability \r\nbirth=12 \r\n";
        assert_eq!(parse(text.as_bytes()), Ok(Contents::Mnemonic("abandon ability", 12)));
        assert_eq!(parse(&[0xFF, b'K', b'W', b'W', 1, 0]), Ok(Contents::Bytes));

        for (text, error) in [
            ("", "the file holds no key"),
            ("# only\n", "the file holds no key"),
            ("tpubD\ntpubE\n", "line 2 is not birth=<height>"),
            ("tpubD\nbirth=-1\n", "line 2 is not a block height"),
            ("tpubD\nbirth=1\n\nbirth=2\n", "line 4 is a second birth height"),
        ] {
            assert_eq!(parse(text.as_bytes()), Err(error.to_owned()), "{text:?}");
        }
    }

    #[test]
    fn the_nodes_own_directories_hold_no_wallet_file() {
        let dir = tempfile::tempdir().unwrap();
        let net = dir.path();
        std::fs::create_dir(net.join("wallets")).unwrap();
        std::fs::write(net.join("wallets/key"), "x").unwrap();
        for name in ["spv/key", "wallets/key", "backups/key", "x/../spv/key", "./spv"] {
            let Err(InitFailure::Error(text)) = refuse_dirs(&net.join(name), net) else {
                panic!("{name}");
            };
            assert!(text.starts_with("-spvwallet must not point into "), "{text}");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(net.join("wallets/key"), net.join("link")).unwrap();
            assert!(refuse_dirs(&net.join("link"), net).is_err());
        }
        for name in ["key", "keys/key", "spv-key", "spv/../key"] {
            assert!(refuse_dirs(&net.join(name), net).is_ok(), "{name}");
        }
    }
}
