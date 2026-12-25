//! V-WALLET: the power cut while wallets hand out addresses, send and are encrypted.
//!
//! One boot makes the wallets of [`WALLETS`], with mature coins in each. A lap works on a copy of
//! that disk: addresses, change addresses, sends, blocks, and once the encryption of the last
//! wallet, on wallets drawn from the seed. The cut comes right after an address was handed out, or
//! at a random moment, so also inside a call. After it, every address the node ever answered with
//! must still sign, every send must still be in its wallet, no wallet may hand out an address
//! twice, and an encrypted wallet must open with its passphrase.

use serde_json::{Value, json};

use super::*;
use crate::RpcError;

/// The wallets by name; all but `LEGACY` hold descriptors.
const WALLETS: [&str; 4] = ["plain", "legacy", "locked", "late"];
const LEGACY: usize = 1;
/// Encrypted from the start.
const LOCKED: usize = 2;
/// Encrypted during a lap.
const LATE: usize = 3;
const PASSPHRASE: &str = "st3b";
/// How long an unlocked wallet stays so: longer than a boot.
const UNLOCKED_S: u64 = 3600;
/// The blocks of each wallet's own, which then mature.
const COINBASES: usize = 5;
const MATURITY: usize = 100;
/// A cut after an address comes on one of this many.
const ADDRESSES: u64 = 8;
/// The latest cut at a random moment.
const WORK_MS: u64 = 3000;
/// The most cuts in a lap.
const CUTS: u64 = 3;

/// What `LATE`'s encryption came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Late {
    Plain,
    /// `encryptwallet` had not answered at the cut: either state is right.
    Asked,
    Encrypted,
}

impl Late {
    /// Whether a wallet found `encrypted` (or not) is what the node had answered.
    fn allows(self, encrypted: bool) -> bool {
        match self {
            Late::Plain => !encrypted,
            Late::Asked => true,
            Late::Encrypted => encrypted,
        }
    }
}

/// Every answer the wallets must still hold.
#[derive(Clone, Debug)]
struct Told {
    addresses: [Vec<String>; WALLETS.len()],
    sends: [Vec<String>; WALLETS.len()],
    late: Late,
}

impl Told {
    fn answers(&self) -> usize {
        self.addresses.iter().chain(&self.sends).map(Vec::len).sum::<usize>()
            + usize::from(self.late == Late::Encrypted)
    }
}

/// The disk every lap copies, and what its wallets answered.
pub(super) struct Base {
    pub(super) disk: Disk,
    told: Told,
    args: Vec<String>,
}

/// The clients of one boot.
struct Wallets {
    node: Client,
    each: Vec<Client>,
}

impl Wallets {
    fn new(guest: &Guest) -> io::Result<Wallets> {
        Ok(Wallets {
            node: guest.rpc().map_err(io::Error::other)?,
            each: WALLETS
                .iter()
                .map(|w| guest.wallet_rpc(w))
                .collect::<Result<_, _>>()
                .map_err(io::Error::other)?,
        })
    }

    fn unlock(&self, wallet: usize) -> Result<(), RpcError> {
        let args = [json!(PASSPHRASE), json!(UNLOCKED_S)];
        self.each[wallet].call("walletpassphrase", &args).map(drop)
    }

    /// A text answer: an address, a signature or a transaction id.
    fn text(&self, wallet: usize, method: &str, args: &[Value]) -> Result<String, RpcError> {
        let got = self.each[wallet].call(method, args)?;
        got.as_str().map(str::to_owned).ok_or_else(|| format!("{method}: {got}").into())
    }

    fn mine(&self, blocks: usize, address: &str) -> Result<(), RpcError> {
        self.node.call("generatetoaddress", &[json!(blocks), json!(address)]).map(drop)
    }
}

/// One boot on an empty disk: the wallets, an address and [`COINBASES`] mature coinbases each,
/// and a clean stop. `None` with the failures in the report.
pub(super) fn base(
    ctx: &Ctx,
    report: &mut Report,
    empty: &Disk,
    run_dir: &Path,
) -> io::Result<Option<Base>> {
    let dir = run_dir.join("wallets");
    private_dir(&dir)?;
    let disk = empty.copy_to(&dir.join("data.raw"))?;
    let mut args = ctx.args.clone();
    args.extend(["-fallbackfee=0.00001", "-keypool=20"].map(str::to_owned));
    let boot = report.boots;
    report.boots += 1;
    let Booted {
        mut guest,
        ready,
        ..
    } = ctx.vm.boot_ready(boot, &dir, &disk, ctx.cfg.fs, &args, None)?;
    report.boot_times.push(ready.map_err(io::Error::other)?);
    let wallets = Wallets::new(&guest)?;
    let made = (|| -> Result<Told, RpcError> {
        let mut told = Told {
            addresses: Default::default(),
            sends: Default::default(),
            late: Late::Plain,
        };
        for (w, name) in WALLETS.iter().enumerate() {
            let passphrase = if w == LOCKED {
                PASSPHRASE
            } else {
                ""
            };
            let args = json!([name, false, false, passphrase, false, w != LEGACY, true]);
            let args = args.as_array().expect("an array");
            wallets.node.call("createwallet", args)?;
            let address = wallets.text(w, "getnewaddress", &[])?;
            wallets.mine(COINBASES, &address)?;
            told.addresses[w].push(address);
        }
        wallets.mine(MATURITY, &told.addresses[0][0])?;
        Ok(told)
    })();
    match made {
        Ok(told) => {
            stop(&wallets.node, &mut guest, boot, report)?;
            Ok(report.failures.is_empty().then_some(Base {
                disk,
                told,
                args,
            }))
        }
        Err(e) => {
            report.failures.push(format!("boot {boot}: making the wallets: {e}"));
            end_boot(&mut guest, boot, false, report)?;
            Ok(None)
        }
    }
}

/// When a boot's work is cut.
#[derive(Clone, Copy, Debug)]
enum Cut {
    /// Once this many addresses were handed out, straight after the last.
    AfterAddress(u64),
    At(Duration),
}

fn draw_cut(rng: &mut Rng) -> Cut {
    if rng.below(2) == 0 {
        Cut::AfterAddress(1 + rng.below(ADDRESSES))
    } else {
        Cut::At(Duration::from_millis(rng.below(WORK_MS + 1)))
    }
}

/// How a boot's work ended: the cut, and the call that failed. No cut means that a call failed
/// first.
struct Ended {
    kill: Option<Kill>,
    failed: Option<(RpcError, Instant)>,
}

/// Works on the wallets until the power goes, with every answer into `told`.
fn work(
    guest: &Guest,
    wallets: &Wallets,
    rng: &mut Rng,
    told: &mut Told,
    cut: Cut,
) -> io::Result<Ended> {
    let started = Instant::now();
    let (mut addresses, after) = (
        0,
        match cut {
            Cut::AfterAddress(n) => Some(n),
            Cut::At(_) => None,
        },
    );
    let killer = match cut {
        Cut::At(at) => {
            let tail = Tail::at_end(guest.console_path())?;
            Some(Killer::spawn(guest, tail, Plan::At(at), None, Arc::default(), Arc::default()))
        }
        Cut::AfterAddress(_) => None,
    };
    let open = rng.below(2) == 0;
    let mut result = if open {
        wallets.unlock(LOCKED)
    } else {
        Ok(())
    };
    while result.is_ok() {
        result = one_call(wallets, rng, told, open).map(|address| addresses += u64::from(address));
        if after.is_some_and(|n| addresses >= n) {
            let armed_at = Instant::now();
            let landed = guest.power_cut()?;
            let kill = Kill {
                after: started.elapsed(),
                line: None,
                armed_at,
                landed,
            };
            return Ok(Ended {
                kill: Some(kill),
                failed: None,
            });
        }
    }
    let failed = result.err().map(|e| (e, Instant::now()));
    Ok(Ended {
        kill: killer.map(Killer::finish).transpose()?.flatten(),
        failed,
    })
}

/// One call drawn from the seed; whether it handed out an address. `open`: `LOCKED` is unlocked.
fn one_call(
    wallets: &Wallets,
    rng: &mut Rng,
    told: &mut Told,
    open: bool,
) -> Result<bool, RpcError> {
    let w = rng.below(WALLETS.len() as u64) as usize;
    match rng.below(12) {
        0..6 => {
            let address = wallets.text(w, "getnewaddress", &[])?;
            told.addresses[w].push(address);
            return Ok(true);
        }
        6 => {
            let address = wallets.text(w, "getrawchangeaddress", &[])?;
            told.addresses[w].push(address);
        }
        7..10 if (w != LOCKED || open) && (w != LATE || told.late == Late::Plain) => {
            let to = &told.addresses[(w + 1) % WALLETS.len()][0];
            let txid = wallets.text(w, "sendtoaddress", &[json!(to), json!(1)])?;
            told.sends[w].push(txid);
        }
        10 => wallets.mine(1, &told.addresses[w][0])?,
        11 if told.late == Late::Plain => {
            told.late = Late::Asked;
            wallets.text(LATE, "encryptwallet", &[json!(PASSPHRASE)])?;
            told.late = Late::Encrypted;
        }
        _ => {}
    }
    Ok(false)
}

/// What the wallets of a boot after a cut lost of `told`; settles an encryption that was asked for.
fn check(wallets: &Wallets, told: &mut Told) -> Result<Vec<String>, RpcError> {
    const SIGNED: &str = "still here";
    let mut lost = Vec::new();
    for (w, name) in WALLETS.iter().enumerate() {
        let info = wallets.each[w].call("getwalletinfo", &[])?;
        let encrypted = info.get("unlocked_until").is_some();
        let allowed = match w {
            LOCKED => encrypted,
            LATE => told.late.allows(encrypted),
            _ => !encrypted,
        };
        if !allowed {
            lost.push(format!("wallet {name}: encrypted {encrypted}, {:?}", told.late));
        }
        if w == LATE {
            told.late = if encrypted {
                Late::Encrypted
            } else {
                Late::Plain
            };
        }
        if encrypted && let Err(e) = wallets.unlock(w) {
            lost.push(format!("wallet {name}: its passphrase: {e}"));
            continue;
        }
        for address in &told.addresses[w] {
            let signs =
                wallets.text(w, "signmessage", &[json!(address), json!(SIGNED)]).and_then(|s| {
                    let args = [json!(address), json!(s), json!(SIGNED)];
                    wallets.node.call("verifymessage", &args)
                });
            match signs {
                Ok(Value::Bool(true)) => {}
                Ok(_) => lost.push(format!("wallet {name}: {address}: a wrong signature")),
                Err(e) => lost.push(format!("wallet {name}: {address} does not sign: {e}")),
            }
        }
        for txid in &told.sends[w] {
            if let Err(e) = wallets.each[w].call("gettransaction", &[json!(txid)]) {
                lost.push(format!("wallet {name}: its send {txid}: {e}"));
            }
        }
        for method in ["getnewaddress", "getrawchangeaddress"] {
            let address = wallets.text(w, method, &[])?;
            if told.addresses[w].contains(&address) {
                lost.push(format!("wallet {name}: {method} handed out {address} again"));
            } else {
                told.addresses[w].push(address);
            }
        }
        if encrypted {
            wallets.each[w].call("walletlock", &[])?;
        }
    }
    Ok(lost)
}

/// One lap; whether it passed.
pub(super) fn lap(
    ctx: &Ctx,
    rng: &mut Rng,
    report: &mut Report,
    lap: usize,
    base: &Base,
    dir: &Path,
) -> io::Result<bool> {
    let failed_before = report.failures.len();
    let disk = base.disk.copy_to(&dir.join("data.raw"))?;
    let mut told = base.told.clone();
    let mut cuts_left = 1 + rng.below(CUTS);
    let mut unchecked: Option<(usize, Instant)> = None;
    let mut clean = false;
    loop {
        let boot = report.boots;
        report.boots += 1;
        let started = Instant::now();
        let Booted {
            mut guest,
            ready,
            ..
        } = ctx.vm.boot_ready(boot, dir, &disk, ctx.cfg.fs, &base.args, None)?;
        match ready {
            Ok(t) => report.boot_times.push(t),
            Err(e) => {
                report.failures.push(format!("C1: boot {boot}: {e}"));
                end_boot(&mut guest, boot, false, report)?;
                break;
            }
        }
        let wallets = Wallets::new(&guest)?;
        if let Some((k, since)) = unchecked.take() {
            match check(&wallets, &mut told) {
                Ok(lost) => {
                    report.failures.extend(lost.into_iter().map(|l| format!("boot {boot}: {l}")));
                }
                Err(e) => report.failures.push(format!("boot {boot}: checking the wallets: {e}")),
            }
            report.kills[k].cycle = Some(since.elapsed());
            if report.failures.len() > failed_before {
                end_boot(&mut guest, boot, false, report)?;
                break;
            }
        }
        if cuts_left == 0 {
            stop(&wallets.node, &mut guest, boot, report)?;
            clean = true;
            break;
        }
        cuts_left -= 1;
        let cut = draw_cut(rng);
        let answers = told.answers();
        let Ended {
            kill,
            failed,
        } = work(&guest, &wallets, rng, &mut told, cut)?;
        println!("boot {boot}: {cut:?}, {} answers", told.answers() - answers);
        let Some(kill) = kill else {
            let why = failed.map_or(String::new(), |(e, _)| format!(": {e}"));
            report.failures.push(format!("boot {boot}: a call failed before the cut{why}"));
            end_boot(&mut guest, boot, false, report)?;
            break;
        };
        let early = failed.map(|(e, at)| (io::Error::other(e), at));
        let early = early.as_ref().map(|(e, at)| (e, *at));
        report.failures.extend(kill_failures(boot, &kill, early));
        end_boot(&mut guest, boot, true, report)?;
        let workload = (0, guest.console_path().to_owned());
        let record = KillRecord::new(lap, boot, report.kind, kill, Floor::Start, workload);
        let k = report.record(record);
        report.classify(k, told.answers() > answers || told.late == Late::Asked);
        unchecked = Some((k, started));
        if report.failures.len() > failed_before {
            break;
        }
    }
    finish_disk(ctx, report, lap, disk, clean, failed_before)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answered_encryption_must_stand_and_an_asked_one_may() {
        assert!(Late::Plain.allows(false) && !Late::Plain.allows(true));
        assert!(Late::Asked.allows(false) && Late::Asked.allows(true));
        assert!(!Late::Encrypted.allows(false) && Late::Encrypted.allows(true));
    }

    #[test]
    fn cuts_come_after_an_address_and_at_any_moment() {
        let mut rng = Rng::new(9);
        let (mut after, mut at) = (0, 0);
        for _ in 0..200 {
            match draw_cut(&mut rng) {
                Cut::AfterAddress(n) => {
                    assert!((1..=ADDRESSES).contains(&n));
                    after += 1;
                }
                Cut::At(t) => {
                    assert!(t <= Duration::from_millis(WORK_MS));
                    at += 1;
                }
            }
        }
        assert!(after > 60 && at > 60, "{after} {at}");
    }
}
