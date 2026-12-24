//! A Unix's terminal.

use std::io::Read;

use super::Key;

/// Standard input without the buffer of [`std::io::stdin`], which is never cleared.
#[derive(Default)]
pub struct Stdin;

impl Read for Stdin {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        Ok(rustix::io::read(rustix::stdio::stdin(), buf)?)
    }
}

pub(crate) fn is_terminal() -> bool {
    rustix::termios::isatty(rustix::stdio::stdin())
}

/// Takes each key as it is typed, and shows none, until it is dropped. A program that the terminal
/// stops or suspends would leave it so; these keys come as bytes too.
pub(crate) struct Hidden(rustix::termios::Termios);

impl Hidden {
    pub(crate) fn start() -> std::io::Result<Self> {
        use rustix::termios::{
            LocalModes, OptionalActions, SpecialCodeIndex, tcgetattr, tcsetattr,
        };
        let before = tcgetattr(rustix::stdio::stdin())?;
        let mut hidden = before.clone();
        hidden.local_modes -= LocalModes::ECHO
            | LocalModes::ECHONL
            | LocalModes::ICANON
            | LocalModes::IEXTEN
            | LocalModes::ISIG;
        hidden.special_codes[SpecialCodeIndex::VMIN] = 1;
        hidden.special_codes[SpecialCodeIndex::VTIME] = 0;
        // Without what was typed before the prompt, as it did show.
        tcsetattr(rustix::stdio::stdin(), OptionalActions::Flush, &hidden)?;
        Ok(Self(before))
    }

    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    pub(crate) fn is_utf8(&self) -> bool {
        self.0.input_modes.contains(rustix::termios::InputModes::IUTF8)
    }

    #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
    pub(crate) fn is_utf8(&self) -> bool {
        true
    }

    pub(crate) fn key(&self, byte: u8) -> Key {
        use rustix::termios::SpecialCodeIndex as Code;
        const KEYS: [(Code, Key); 7] = [
            (Code::VINTR, Key::Stop),
            (Code::VQUIT, Key::Stop),
            (Code::VSUSP, Key::Stop),
            (Code::VEOF, Key::End),
            (Code::VERASE, Key::Erase),
            (Code::VWERASE, Key::EraseWord),
            (Code::VKILL, Key::EraseLine),
        ];
        match byte {
            b'\n' | b'\r' => Key::Enter,
            // A key that is not set has the code 0.
            0 => Key::Other,
            _ => KEYS
                .into_iter()
                .find(|(code, _)| self.0.special_codes[*code] == byte)
                .map_or(Key::Other, |(_, key)| key),
        }
    }
}

impl Drop for Hidden {
    fn drop(&mut self) {
        use rustix::termios::{OptionalActions, tcsetattr};
        // What is left of a secret does not go to the shell.
        let _ = tcsetattr(rustix::stdio::stdin(), OptionalActions::Flush, &self.0);
    }
}
