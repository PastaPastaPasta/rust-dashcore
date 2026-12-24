//! Standard input, and the terminal that secrets are typed at.

#[cfg_attr(unix, path = "terminal/unix.rs")]
#[cfg_attr(windows, path = "terminal/windows.rs")]
mod sys;

pub use sys::Stdin;
pub(crate) use sys::{Hidden, is_terminal};

/// What a typed byte does.
#[derive(Clone, Copy)]
pub(crate) enum Key {
    Enter,
    End,
    Stop,
    Erase,
    EraseWord,
    EraseLine,
    Other,
}
