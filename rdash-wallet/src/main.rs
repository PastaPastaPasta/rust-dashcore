//! The `rdash-wallet` binary.

use std::io::IsTerminal as _;

fn main() {
    let argv: Result<Vec<String>, _> = std::env::args_os().map(|a| a.into_string()).collect();
    let mut out = std::io::stdout().lock();
    let terminal = out.is_terminal();
    let status = match argv {
        Ok(argv) => rdash_wallet::main_with(&argv, &mut out, terminal),
        Err(_) => {
            eprintln!("Error parsing command line arguments: an argument is not valid UTF-8");
            1
        }
    };
    let status = match synced(&out) {
        Err(e) if status == 0 => {
            eprintln!("Error: cannot write the output: {e}");
            1
        }
        _ => status,
    };
    std::process::exit(status);
}

/// Syncs an output that is a file: some filesystems report a full disk only then. macOS's sync
/// fails on filesystems that lack it.
#[cfg(target_os = "linux")]
fn synced(out: &std::io::StdoutLock<'_>) -> std::io::Result<()> {
    let file = std::fs::File::from(std::os::fd::AsFd::as_fd(out).try_clone_to_owned()?);
    if file.metadata()?.is_file() {
        file.sync_all()?;
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn synced(_: &std::io::StdoutLock<'_>) -> std::io::Result<()> {
    Ok(())
}
