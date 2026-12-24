//! The Windows console.

use std::fs::File;
use std::io::{self, IsTerminal as _, Read};
use std::os::windows::io::{AsHandle, AsRawHandle};
use std::sync::atomic::{AtomicU32, Ordering};

use windows_sys::Win32::System::Console::{
    CONSOLE_MODE, CTRL_BREAK_EVENT, ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT,
    ENABLE_VIRTUAL_TERMINAL_INPUT, FlushConsoleInputBuffer, GetConsoleMode, ReadConsoleW,
    SetConsoleCtrlHandler, SetConsoleMode,
};
use zeroize::Zeroizing;

use super::Key;

/// Standard input without the buffer of [`std::io::stdin`], which is never cleared. What is typed
/// at a console comes as UTF-8, whatever its code page.
#[derive(Default)]
pub struct Stdin {
    /// The bytes of the last character that were not taken yet, the first one last.
    rest: Zeroizing<Vec<u8>>,
}

impl Read for Stdin {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if mode().is_err() {
            return File::from(io::stdin().as_handle().try_clone_to_owned()?).read(buf);
        }
        if self.rest.is_empty() {
            let mut units = Zeroizing::new([0u16; 2]);
            units[0] = typed()?;
            let mut len = 1;
            if (0xd800..0xdc00).contains(&units[0]) {
                units[1] = typed()?;
                len = 2;
            }
            // Never grows, so it leaves no copy behind.
            self.rest.reserve_exact(8);
            for c in char::decode_utf16(units[..len].iter().copied()) {
                let mut utf8 = Zeroizing::new([0u8; 4]);
                let c = c.unwrap_or(char::REPLACEMENT_CHARACTER).encode_utf8(&mut *utf8);
                self.rest.extend_from_slice(c.as_bytes());
            }
            self.rest.reverse();
        }
        buf[0] = self.rest.pop().expect("a character has a byte");
        Ok(1)
    }
}

/// The next UTF-16 unit typed at the console.
fn typed() -> io::Result<u16> {
    let (mut unit, mut read) = (Zeroizing::new(0u16), 0);
    while read == 0 {
        // SAFETY: `unit` has room for the one unit asked for, `read` is a valid out-pointer, and
        // the control may be null.
        let done = unsafe {
            ReadConsoleW(
                io::stdin().as_raw_handle(),
                (&raw mut *unit).cast(),
                1,
                &mut read,
                std::ptr::null(),
            )
        };
        if done == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(*unit)
}

fn mode() -> io::Result<CONSOLE_MODE> {
    let mut mode = 0;
    // SAFETY: `mode` is a valid out-pointer.
    if unsafe { GetConsoleMode(io::stdin().as_raw_handle(), &mut mode) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(mode)
}

/// Sets the console's mode and drops what was typed and not read.
fn set_mode(mode: CONSOLE_MODE) -> io::Result<()> {
    let stdin = io::stdin().as_raw_handle();
    let done = |done| {
        if done == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    };
    // SAFETY: the call takes no pointer.
    let set = done(unsafe { SetConsoleMode(stdin, mode) });
    // SAFETY: as above.
    let flushed = done(unsafe { FlushConsoleInputBuffer(stdin) });
    set.and(flushed)
}

/// Also for the terminal of Git Bash, a pipe to a program that shows what is typed.
/// [`Hidden::start`] refuses that one.
pub(crate) fn is_terminal() -> bool {
    io::stdin().is_terminal()
}

/// The mode to put back while a [`Hidden`] lives.
static BEFORE: AtomicU32 = AtomicU32::new(0);

/// Ctrl-Break ends the program without a drop, whatever the console's mode is.
unsafe extern "system" fn put_back(event: u32) -> i32 {
    if event == CTRL_BREAK_EVENT {
        let _ = set_mode(BEFORE.load(Ordering::SeqCst));
    }
    // The next handler goes on, which ends the program.
    0
}

/// Takes each key as it is typed, and shows none, until it is dropped.
pub(crate) struct Hidden(CONSOLE_MODE);

impl Hidden {
    pub(crate) fn start() -> io::Result<Self> {
        let before = mode().map_err(|_| {
            io::Error::other("this terminal is not a console. Use cmd or PowerShell, or winpty")
        })?;
        BEFORE.store(before, Ordering::SeqCst);
        // SAFETY: `put_back` is a handler that lives as long as the program.
        if unsafe { SetConsoleCtrlHandler(Some(put_back), 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // Dropped, and the mode put back, when the call below fails.
        let hidden = Self(before);
        // Without what was typed before the prompt, as it did show.
        set_mode(
            before
                & !(ENABLE_ECHO_INPUT
                    | ENABLE_LINE_INPUT
                    | ENABLE_PROCESSED_INPUT
                    | ENABLE_VIRTUAL_TERMINAL_INPUT),
        )?;
        Ok(hidden)
    }

    pub(crate) fn is_utf8(&self) -> bool {
        true
    }

    /// The keys of a console's own line input.
    pub(crate) fn key(&self, byte: u8) -> Key {
        match byte {
            b'\n' | b'\r' => Key::Enter,
            // Ctrl-C.
            0x03 => Key::Stop,
            // Ctrl-Z.
            0x1a => Key::End,
            0x08 => Key::Erase,
            // Ctrl-Backspace.
            0x7f => Key::EraseWord,
            // Esc.
            0x1b => Key::EraseLine,
            _ => Key::Other,
        }
    }
}

impl Drop for Hidden {
    fn drop(&mut self) {
        // What is left of a secret does not go to the shell.
        let _ = set_mode(self.0);
        // SAFETY: as in `start`.
        unsafe { SetConsoleCtrlHandler(Some(put_back), 0) };
    }
}
