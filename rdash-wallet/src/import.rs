//! `import-core` and `import-mnemonic`: the node's wallet from a Dash Core wallet, or from a
//! recovery phrase of any Dash wallet (FR-IMP-03, US-IMP-03 to 06).
//!
//! Secrets are typed, or read from standard input line by line. They are never arguments, which
//! other users of the machine can see.

use std::io::Read;
use std::path::Path;

use dash_coreimport::wallet::phrase::from_phrase;
use dash_coreimport::wallet::plan::{Plan, from_dump, from_wallet};
use dash_coreimport::wallet::{self, CoreWallet, Source, dump};
use dash_params::ChainSetup;
use dashd_wallet_api::{Birth, PhraseImport, SecretBytes, WalletLoader};
use key_wallet::mnemonic::{MnemonicCompat, MnemonicError, WalletMnemonic, core_seed};
use key_wallet::secret::Passphrase;
use unicode_normalization::UnicodeNormalization;
use zeroize::Zeroizing;

/// The longest line taken as a secret.
const MAX_SECRET: usize = 4096;

/// What a phrase alone does not say.
#[derive(Default)]
pub struct PhraseOptions {
    /// Whose rules make its seed; asked for only where they differ.
    pub rules: Option<MnemonicCompat>,
    /// Takes a phrase with a wrong checksum, as Core before v24.0.6 did with some.
    pub weak_checksum: bool,
    /// Unix time before which the wallet was not used.
    pub birth: Option<i64>,
}

/// Standard input without the buffer of [`std::io::stdin`], which is never cleared.
pub struct Stdin;

impl Read for Stdin {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        Ok(rustix::io::read(rustix::stdio::stdin(), buf)?)
    }
}

/// Where secrets are read from.
pub struct Secrets<R> {
    input: R,
    /// Standard input, if it is a terminal: prompts are shown, and typing is not.
    terminal: bool,
}

impl Secrets<Stdin> {
    pub fn stdin() -> Self {
        Self::new(Stdin, rustix::termios::isatty(rustix::stdio::stdin()))
    }
}

impl<R: Read> Secrets<R> {
    fn new(input: R, terminal: bool) -> Self {
        Self {
            input,
            terminal,
        }
    }

    /// One line, without its end.
    fn line(&mut self, prompt: &str) -> Result<Zeroizing<Vec<u8>>, String> {
        let _hidden = if self.terminal {
            eprint!("{prompt}: ");
            Some(Hidden::start().map_err(|e| format!("cannot hide what you type: {e}"))?)
        } else {
            None
        };
        // Never grows, so it leaves no copy behind.
        let mut line = Zeroizing::new(Vec::with_capacity(MAX_SECRET));
        let mut byte = Zeroizing::new([0u8]);
        loop {
            match self.input.read(&mut *byte) {
                Ok(0) if line.is_empty() => return Err(format!("no input for: {prompt}")),
                Ok(0) => break,
                Ok(_) if byte[0] == b'\n' => break,
                Ok(_) if line.len() == MAX_SECRET => return Err("the line is too long".to_owned()),
                Ok(_) => line.push(byte[0]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(format!("cannot read standard input: {e}")),
            }
        }
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        Ok(line)
    }

    /// The new wallet's passphrase: the old wallet's, unless `encrypt` says otherwise.
    fn new_passphrase(
        &mut self,
        encrypt: Option<bool>,
        old: Option<Zeroizing<Vec<u8>>>,
    ) -> Result<Option<SecretBytes>, String> {
        let mut passphrase = match (encrypt, old) {
            (Some(false), _) | (None, None) => return Ok(None),
            (_, Some(old)) => old,
            (Some(true), None) => {
                let new = self.line("Passphrase for the new wallet")?;
                if self.terminal && self.line("The same again")? != new {
                    return Err("the passphrases differ".to_owned());
                }
                new
            }
        };
        if passphrase.is_empty() {
            return Err("the passphrase is empty".to_owned());
        }
        Ok(Some(SecretBytes::new(std::mem::take(&mut *passphrase))))
    }
}

/// Turns the terminal's echo off until it is dropped.
struct Hidden(rustix::termios::Termios);

impl Hidden {
    fn start() -> std::io::Result<Self> {
        use rustix::termios::{LocalModes, OptionalActions, tcgetattr, tcsetattr};
        let before = tcgetattr(rustix::stdio::stdin())?;
        let mut hidden = before.clone();
        hidden.local_modes -= LocalModes::ECHO;
        // The end of the line still shows.
        hidden.local_modes |= LocalModes::ECHONL;
        tcsetattr(rustix::stdio::stdin(), OptionalActions::Now, &hidden)?;
        Ok(Self(before))
    }
}

impl Drop for Hidden {
    fn drop(&mut self) {
        use rustix::termios::{OptionalActions, tcsetattr};
        let _ = tcsetattr(rustix::stdio::stdin(), OptionalActions::Now, &self.0);
    }
}

/// The import of the wallet in `file`: a wallet file or its directory, or what `dumpwallet` or
/// `dash-wallet dump` wrote.
pub fn core_plan<R: Read>(
    file: &Path,
    chain: &ChainSetup,
    encrypt: Option<bool>,
    secrets: &mut Secrets<R>,
) -> Result<Plan, String> {
    let plan = match wallet::read(file).map_err(|e| format!("{}: {e}", file.display()))? {
        Source::Records(raw) => {
            let mut wallet = CoreWallet::load(&raw).map_err(|e| e.to_string())?;
            drop(raw);
            let mut old = None;
            if wallet.is_encrypted() {
                let passphrase = secrets.line("Passphrase of the wallet to import")?;
                wallet.unlock(&passphrase).map_err(|e| e.to_string())?;
                old = Some(passphrase);
            }
            from_wallet(wallet, chain, secrets.new_passphrase(encrypt, old)?)
        }
        Source::Dump(dump) => from_dump(dump, chain, secrets.new_passphrase(encrypt, None)?),
    };
    plan.map_err(|e| e.to_string())
}

/// The import of a phrase, which is asked for.
pub fn phrase_plan<R: Read>(
    options: &PhraseOptions,
    chain: &ChainSetup,
    encrypt: Option<bool>,
    secrets: &mut Secrets<R>,
) -> Result<Plan, String> {
    let typed = secrets.line("Recovery phrase")?;
    let typed = std::str::from_utf8(&typed).map_err(|_| "the phrase is not UTF-8")?;
    // One space between two words, which is what every wallet hashes.
    let mut words = Zeroizing::new(String::with_capacity(typed.len()));
    for word in typed.split_whitespace() {
        if !words.is_empty() {
            words.push(' ');
        }
        words.push_str(word);
    }
    let passphrase = secrets.line("Passphrase of the phrase (empty if it has none)")?;
    let (seed, phrase) = read_phrase(words, passphrase, options)?;
    let encrypt_with = secrets.new_passphrase(encrypt, None)?;
    let birth = options.birth.map_or(Birth::Genesis, Birth::Time);
    from_phrase(&*seed, phrase, birth, chain, encrypt_with)
        .ok_or_else(|| "the phrase makes no key".to_owned())
}

type Seed = Zeroizing<[u8; 64]>;

/// The seed of a phrase, and the phrase in the form that Core makes the same seed of. (But for a
/// passphrase of more than 248 bytes, which Core cuts and BIP39 does not.)
fn read_phrase(
    mut words: Zeroizing<String>,
    mut passphrase: Zeroizing<Vec<u8>>,
    options: &PhraseOptions,
) -> Result<(Seed, PhraseImport), String> {
    let core_error = || WalletMnemonic::parse(&words, MnemonicCompat::DashCore).err();
    let rules = match options.rules {
        Some(rules) => rules,
        None => {
            let both = WalletMnemonic::portability(words.as_bytes(), &passphrase);
            if both.core_accepts && !both.seeds_agree() {
                return Err("Dash Core and other wallets make different keys of this passphrase. \
                            Say whose the phrase is with -mnemonicrules=core or \
                            -mnemonicrules=bip39."
                    .to_owned());
            }
            // Only Core has made wallets of a phrase with a wrong checksum, and all its words are
            // English.
            if options.weak_checksum && core_error() == Some(MnemonicError::Checksum) {
                MnemonicCompat::DashCore
            } else {
                MnemonicCompat::Bip39
            }
        }
    };
    let seed = match WalletMnemonic::parse(&words, rules) {
        Ok(mnemonic) => {
            let seed = mnemonic
                .to_seed(&Passphrase::from_slice(&passphrase))
                .map_err(|error| error.to_string())?;
            if let WalletMnemonic::Bip39(mnemonic) = &mnemonic {
                words = mnemonic.phrase();
                let text = std::str::from_utf8(&passphrase).map_err(|e| e.to_string())?;
                let mut normal = Vec::with_capacity(text.nfkd().map(char::len_utf8).sum());
                for c in text.nfkd() {
                    normal.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
                }
                passphrase = Zeroizing::new(normal);
            }
            seed
        }
        Err(MnemonicError::Checksum)
            if options.weak_checksum && rules == MnemonicCompat::DashCore =>
        {
            core_seed(words.as_bytes(), &passphrase)
        }
        Err(MnemonicError::Checksum) => {
            let mut text =
                "the phrase's checksum is wrong: a word is not the right one, or not in \
                            its place."
                    .to_owned();
            if core_error() == Some(MnemonicError::Checksum) {
                text += " Dash Core before v24.0.6 made wallets of some such phrases; if this is \
                         one of them, use -weakchecksum, and not -mnemonicrules=bip39.";
            }
            return Err(text);
        }
        Err(error) => return Err(error.to_string()),
    };
    let phrase = PhraseImport {
        mnemonic: SecretBytes::new(std::mem::take(&mut *words).into_bytes()),
        passphrase: SecretBytes::new(std::mem::take(&mut *passphrase)),
    };
    Ok((seed, phrase))
}

/// `YYYY-MM-DD` as the Unix time a day before it starts, whatever the time zone it was meant in.
pub fn parse_birth(date: &str) -> Option<i64> {
    let start = dump::parse_time(format!("{date}T00:00:00Z").as_bytes())?;
    Some((start - 24 * 60 * 60).max(1))
}

/// Writes the wallet `name`, and says what is in it and what is not.
pub fn write(loader: &dyn WalletLoader, name: &str, plan: Plan) -> Result<String, String> {
    let Plan {
        import,
        notes,
    } = plan;
    let report = loader.import(name, import).map_err(|e| e.to_string())?;
    let mut text = format!("Wallet \"{name}\" is written.\n");
    for (kind, count) in &report.counts {
        text += &format!("  {kind}: {count}\n");
    }
    for warning in &report.warnings {
        text += &format!("Warning: {warning}\n");
    }
    if !notes.is_empty() {
        text += "What is changed or left out (the wallet keeps this list):\n";
        for note in &notes {
            text += &format!("  {note}\n");
        }
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use dash_params::{ChainParamsBuilder, Network, Release};
    use dashd_wallet_api::RootImport;
    use key_wallet::account::StandardAccountType::{BIP32Account, BIP44Account};
    use key_wallet::{AccountType, ChildIndex};

    use super::*;

    const WORDS: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon \
                         abandon abandon about";

    /// In the form that is hashed: the accents are characters of their own.
    const FRENCH: &str = "abaisser agre\u{301}able inductif agre\u{301}able e\u{301}ligible achat \
                          bolide boucle amateur exister de\u{301}rober bloquer\n\n";

    fn regtest() -> ChainSetup {
        ChainParamsBuilder::new(Network::Regtest, Release::V24_0).build().unwrap()
    }

    fn fixture(file: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../dash-coreimport/tests/data/wallet")
            .join(file)
    }

    fn secrets(input: &[u8]) -> Secrets<&[u8]> {
        Secrets::new(input, false)
    }

    fn passphrase(plan: &Plan) -> Option<&[u8]> {
        plan.import.encrypt_with.as_ref().map(SecretBytes::as_bytes)
    }

    /// The master key a phrase makes, or why there is none.
    fn master(options: &PhraseOptions, input: &[u8]) -> Result<Vec<u8>, String> {
        let plan = phrase_plan(options, &regtest(), None, &mut secrets(input))?;
        match plan.import.seed.unwrap().root {
            RootImport::MasterKey {
                secret,
                ..
            } => Ok(secret.to_vec()),
            RootImport::Seed(_) => panic!("a master key"),
        }
    }

    fn rules(rules: MnemonicCompat) -> PhraseOptions {
        PhraseOptions {
            rules: Some(rules),
            ..PhraseOptions::default()
        }
    }

    #[test]
    fn a_wallet_keeps_its_passphrase_unless_told() {
        let plan = |file: &str, encrypt, input: &[u8]| {
            core_plan(&fixture(file), &regtest(), encrypt, &mut secrets(input))
        };
        let truth = std::fs::read(fixture("bdb-encrypted.json")).unwrap();
        let truth: serde_json::Value = serde_json::from_slice(&truth).unwrap();
        let old = truth["wallet_passphrase"].as_str().unwrap();
        let line = format!("{old}\r\n");
        assert_eq!(
            passphrase(&plan("bdb-encrypted.dat", None, line.as_bytes()).unwrap()),
            Some(old.as_bytes())
        );
        let plain = plan("bdb-encrypted.dat", Some(false), line.as_bytes()).unwrap();
        assert_eq!(passphrase(&plain), None);
        assert!(plan("bdb-encrypted.dat", None, b"wrong\n").is_err());
        assert!(plan("bdb-encrypted.dat", None, b"").err().unwrap().contains("no input"));

        for file in ["bdb-hd.dat", "bdb-hd.records", "bdb-hd.dump"] {
            assert_eq!(passphrase(&plan(file, None, b"").unwrap()), None);
            let encrypted = plan(file, Some(true), b"new").unwrap();
            assert_eq!(passphrase(&encrypted), Some(&b"new"[..]));
            assert_eq!(plan(file, Some(true), b"\n").err().unwrap(), "the passphrase is empty");
        }
        assert!(plan("PROVENANCE.md", None, b"").err().unwrap().contains("not a Dash Core wallet"));
    }

    #[test]
    fn a_phrase_makes_the_seed_of_its_wallet() {
        let any = PhraseOptions::default();
        let plain = master(&any, format!("{WORDS}\n\n").as_bytes()).unwrap();
        let spaced = format!("  {}\n\n", WORDS.replace(' ', "\t  "));
        assert!(master(&any, spaced.as_bytes()).unwrap() == plain);
        assert!(master(&any, format!("{WORDS}\nTREZOR\n").as_bytes()).unwrap() != plain);

        // Unicode's two ways to write an e with an accent are one to BIP39, and two to Core.
        let typed = |e: &str| format!("{WORDS}\ncaf{e}\n");
        let (one, two) = (typed("\u{e9}"), typed("e\u{301}"));
        assert!(master(&any, one.as_bytes()).unwrap_err().contains("-mnemonicrules"));
        let (core, bip39) = (rules(MnemonicCompat::DashCore), rules(MnemonicCompat::Bip39));
        let of = |options, input: &str| master(options, input.as_bytes()).unwrap();
        assert!(of(&bip39, &one) == of(&bip39, &two));
        assert!(of(&core, &one) != of(&core, &two));
        assert!(of(&core, &two) == of(&bip39, &two));

        // The phrase is kept in the form that every wallet makes these keys of.
        let kept = |options, input: &str| {
            let plan = phrase_plan(options, &regtest(), None, &mut secrets(input.as_bytes()));
            plan.unwrap().import.seed.unwrap().phrase.unwrap()
        };
        assert_eq!(kept(&bip39, &one).passphrase.as_bytes(), "cafe\u{301}".as_bytes());
        assert_eq!(kept(&core, &one).passphrase.as_bytes(), "caf\u{e9}".as_bytes());
        let composed = FRENCH.replace("e\u{301}", "\u{e9}");
        assert_ne!(composed, FRENCH);
        assert_eq!(kept(&any, &composed).mnemonic.as_bytes(), FRENCH.trim_end().as_bytes());
    }

    /// The chains are the ones `key-wallet` gives the accounts of the mobile wallets.
    #[test]
    fn a_phrase_finds_the_keys_of_the_mobile_wallets() {
        let standard = |standard_account_type| AccountType::Standard {
            index: ChildIndex::ZERO,
            standard_account_type,
        };
        let accounts: [(AccountType, &[&str]); 5] = [
            (standard(BIP44Account), &["/0", "/1"]),
            (standard(BIP32Account), &["/0", "/1"]),
            (
                AccountType::CoinJoin {
                    index: ChildIndex::ZERO,
                },
                &["/0", "/1"],
            ),
            (AccountType::ProviderVotingKeys, &[""]),
            (AccountType::ProviderOwnerKeys, &[""]),
        ];
        for (chain, network) in [
            (Network::Main, key_wallet::Network::Mainnet),
            (Network::Testnet3, key_wallet::Network::Testnet),
        ] {
            let chain = ChainParamsBuilder::new(chain, Release::V24_0).build().unwrap();
            let input = format!("{WORDS}\n\n");
            let options = PhraseOptions::default();
            let plan = phrase_plan(&options, &chain, None, &mut secrets(input.as_bytes())).unwrap();
            let mut found: Vec<_> = plan
                .import
                .descriptors
                .iter()
                .map(|(d, _)| d.descriptor.split_once('/').unwrap().1.replace('h', "'"))
                .collect();
            let mut expected: Vec<_> = accounts
                .iter()
                .flat_map(|(account, chains)| {
                    let path = account.derivation_path(network).to_string();
                    let path = path.trim_start_matches("m/").to_owned();
                    chains.iter().map(move |chain| format!("{path}{chain}/*)"))
                })
                .collect();
            // dashj's masternodeHoldingsDerivationPath, which `key-wallet` has no account for.
            expected.push(format!("9'/{}'/3'/0'/*)", chain.addr_params.bip44_idx));
            found.sort();
            expected.sort();
            assert_eq!(found, expected);
        }
    }

    #[test]
    fn a_weak_checksum_is_taken_only_when_asked() {
        let truth = std::fs::read(fixture("desc-weak.json")).unwrap();
        let truth: serde_json::Value = serde_json::from_slice(&truth).unwrap();
        let input = format!("{}\n\n", truth["mnemonic"].as_str().unwrap());
        let refusal = master(&PhraseOptions::default(), input.as_bytes()).unwrap_err();
        assert!(refusal.contains("-weakchecksum"));
        let weak = PhraseOptions {
            weak_checksum: true,
            ..PhraseOptions::default()
        };
        let core = core_plan(&fixture("desc-weak.dat"), &regtest(), None, &mut secrets(b""));
        let RootImport::MasterKey {
            secret,
            ..
        } = core.unwrap().import.seed.unwrap().root
        else {
            panic!("a master key")
        };
        assert!(master(&weak, input.as_bytes()).unwrap() == secret.to_vec());
        // The option says nothing of a phrase that is right, or that Core never had.
        let good = format!("{WORDS}\n\n");
        assert!(
            master(&weak, good.as_bytes()) == master(&PhraseOptions::default(), good.as_bytes())
        );
        assert!(master(&weak, FRENCH.as_bytes()).is_ok());
        let bip39 = PhraseOptions {
            weak_checksum: true,
            ..rules(MnemonicCompat::Bip39)
        };
        assert!(master(&bip39, input.as_bytes()).unwrap_err().contains("-weakchecksum, and not"));
        let unknown = master(&weak, b"abandon abandon nonesuch\n\n").unwrap_err();
        assert!(!unknown.contains("nonesuch"), "an error quotes no word");
    }

    #[test]
    fn a_birth_is_a_date() {
        assert_eq!(parse_birth("2020-01-02"), Some(1_577_836_800));
        assert_eq!(parse_birth("1970-01-01"), Some(1));
        for date in ["2020-02-30", "2020", "yesterday", ""] {
            assert_eq!(parse_birth(date), None);
        }
    }

    #[test]
    fn a_line_too_long_is_refused() {
        assert_eq!(secrets(&[b'a'; MAX_SECRET]).line("x").unwrap().len(), MAX_SECRET);
        assert!(secrets(&[b'a'; MAX_SECRET + 1]).line("x").is_err());
    }
}
