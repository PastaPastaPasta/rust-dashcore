//! Core's `RegisterPrettySignalHandlers`: a signal whose default action is a core dump is reported
//! on stderr and in the debug log, then the process aborts.
//!
//! Core formats and logs inside its handler, which can hang it there. Here the handler only stores
//! the stack's addresses and wakes the signals thread, which reports; without an answer in time it
//! writes the first line itself.
// Core: v24.0.7 src/stacktraces.cpp:771-872

use std::ffi::{CStr, c_int, c_void};
use std::io::Write as _;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicUsize, Ordering};

use dash_args::crashinfo::{CrashInfo, crash_info_str};
use dashd_node::logging::Logger;

const SIGNALS: &[c_int] = &[
    libc::SIGABRT,
    libc::SIGBUS,
    libc::SIGFPE,
    libc::SIGILL,
    libc::SIGQUIT,
    libc::SIGSEGV,
    libc::SIGSYS,
    libc::SIGTRAP,
    libc::SIGXCPU,
    libc::SIGXFSZ,
    #[cfg(target_vendor = "apple")]
    libc::SIGEMT,
];

/// Core: `GetStackFrames(0, 16)`.
const MAX_FRAMES: usize = 16;
/// How long the handler waits for the report, in steps of 10 ms.
const WAIT_STEPS: usize = 500;

type SigAction = extern "C" fn(c_int, *mut libc::siginfo_t, *mut c_void);

/// Each signal's first line, by [`SIGNALS`]' order.
static LINES: OnceLock<Vec<String>> = OnceLock::new();
/// The handlers Rust's runtime set for SIGSEGV and SIGBUS, which name a thread that overflowed its
/// stack.
static RUNTIME: OnceLock<[Option<SigAction>; 2]> = OnceLock::new();
/// A signal is being handled.
static CRASHED: AtomicBool = AtomicBool::new(false);
/// The signal to report, 0 for none.
static PENDING: AtomicI32 = AtomicI32::new(0);
static REPORTED: AtomicBool = AtomicBool::new(false);
static FRAMES: [AtomicPtr<c_void>; MAX_FRAMES] =
    [const { AtomicPtr::new(std::ptr::null_mut()) }; MAX_FRAMES];
static FRAME_COUNT: AtomicUsize = AtomicUsize::new(0);

#[cfg(any(target_env = "gnu", target_vendor = "apple"))]
fn stack(frames: &mut [*mut c_void; MAX_FRAMES]) -> usize {
    // SAFETY: `frames` has room for `MAX_FRAMES` addresses. `install` made the first call, which
    // loads the unwinder; later ones do not allocate.
    let n = unsafe { libc::backtrace(frames.as_mut_ptr(), MAX_FRAMES as c_int) };
    usize::try_from(n).unwrap_or(0)
}

#[cfg(not(any(target_env = "gnu", target_vendor = "apple")))]
fn stack(_: &mut [*mut c_void; MAX_FRAMES]) -> usize {
    0
}

fn pause() {
    let ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 10_000_000,
    };
    // SAFETY: `nanosleep` is async-signal-safe and only reads `ts`.
    unsafe {
        libc::nanosleep(&ts, std::ptr::null_mut());
    }
}

fn index(sig: c_int) -> Option<usize> {
    SIGNALS.iter().position(|&s| s == sig)
}

/// Async-signal-safe: atomics, `backtrace`, `write`, `nanosleep`, `sigaction` and `abort`.
extern "C" fn handle(sig: c_int, info: *mut libc::siginfo_t, context: *mut c_void) {
    let runtime = RUNTIME.get().and_then(|r| match sig {
        libc::SIGSEGV => r[0],
        libc::SIGBUS => r[1],
        _ => None,
    });
    if let Some(runtime) = runtime {
        // It aborts after a stack overflow, which brings SIGABRT here. For anything else it puts
        // back the default action and returns.
        runtime(sig, info, context);
    }
    if CRASHED.swap(true, Ordering::SeqCst) {
        // Another thread is on its way to the abort, or this one crashed again in here.
        for _ in 0..2 * WAIT_STEPS {
            pause();
        }
        abort();
    }
    let mut frames = [std::ptr::null_mut(); MAX_FRAMES];
    let n = stack(&mut frames);
    for (slot, frame) in FRAMES.iter().zip(frames) {
        slot.store(frame, Ordering::SeqCst);
    }
    FRAME_COUNT.store(n, Ordering::SeqCst);
    PENDING.store(sig, Ordering::SeqCst);
    if crate::signals::wake() {
        for _ in 0..WAIT_STEPS {
            if REPORTED.load(Ordering::SeqCst) {
                break;
            }
            pause();
        }
    }
    // The report starts when it takes the signal, so it is never written twice.
    if PENDING.swap(0, Ordering::SeqCst) != 0
        && let Some(line) = index(sig).and_then(|i| LINES.get()?.get(i))
    {
        // SAFETY: `line` is a static's; `write` is async-signal-safe.
        unsafe {
            libc::write(libc::STDERR_FILENO, line.as_ptr().cast(), line.len());
        }
    }
    abort();
}

/// Dies of SIGABRT, without coming back to [`handle`].
fn abort() -> ! {
    // SAFETY: both are async-signal-safe.
    unsafe {
        libc::signal(libc::SIGABRT, libc::SIG_DFL);
        libc::abort();
    }
}

/// Installs the handlers, as Core does first in `main`.
pub fn install() {
    LINES.get_or_init(|| {
        SIGNALS
            .iter()
            .map(|&sig| {
                // SAFETY: a valid string or null, copied before the next call.
                let name = unsafe {
                    let name = libc::strsignal(sig);
                    (!name.is_null()).then(|| CStr::from_ptr(name).to_string_lossy().into_owned())
                };
                format!("Posix Signal: {}\n", name.as_deref().unwrap_or("UNKNOWN"))
            })
            .collect()
    });
    stack(&mut [std::ptr::null_mut(); MAX_FRAMES]);
    RUNTIME.get_or_init(|| [runtime_handler(libc::SIGSEGV), runtime_handler(libc::SIGBUS)]);
    for &sig in SIGNALS {
        // SAFETY: an all-zero `sigaction` is valid; see `handle`.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = handle as SigAction as libc::sighandler_t;
            libc::sigemptyset(&mut sa.sa_mask);
            sa.sa_flags = libc::SA_SIGINFO;
            if matches!(sig, libc::SIGSEGV | libc::SIGBUS) {
                // The runtime's own stack for it: a thread that overflowed has none left.
                sa.sa_flags |= libc::SA_ONSTACK;
            }
            libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
    }
}

fn runtime_handler(sig: c_int) -> Option<SigAction> {
    // SAFETY: a null `act` only reads the disposition. A handler set with `SA_SIGINFO` has
    // `SigAction`'s signature.
    unsafe {
        let mut old: libc::sigaction = std::mem::zeroed();
        let set = libc::sigaction(sig, std::ptr::null(), &mut old) == 0
            && old.sa_flags & libc::SA_SIGINFO != 0
            && old.sa_sigaction != libc::SIG_DFL
            && old.sa_sigaction != libc::SIG_IGN;
        set.then(|| std::mem::transmute::<libc::sighandler_t, SigAction>(old.sa_sigaction))
    }
}

/// An address as its offset in the program or library it lies in, with that file and the
/// function where the file names it.
fn locate(pc: *mut c_void) -> (u64, Vec<u8>, Vec<u8>) {
    let bytes = |s: *const libc::c_char| {
        // SAFETY: null, or a string of a loaded file.
        (!s.is_null()).then(|| unsafe { CStr::from_ptr(s) }.to_bytes().to_vec()).unwrap_or_default()
    };
    // SAFETY: `info` is a valid output buffer.
    unsafe {
        let mut info: libc::Dl_info = std::mem::zeroed();
        if libc::dladdr(pc, &mut info) == 0 {
            return (pc as u64, Vec::new(), Vec::new());
        }
        (
            (pc as u64).wrapping_sub(info.dli_fbase as u64),
            bytes(info.dli_fname),
            bytes(info.dli_sname),
        )
    }
}

/// On the signals thread: reports the signal a handler waits with, if any.
// Core: v24.0.7 src/stacktraces.cpp:532-538 PrintCrashInfo
pub fn report(logger: &Logger) {
    let sig = PENDING.swap(0, Ordering::SeqCst);
    let Some(line) = index(sig).and_then(|i| LINES.get()?.get(i)) else {
        return;
    };
    let frames = FRAMES[..FRAME_COUNT.load(Ordering::SeqCst)].iter();
    let frames = frames.map(|f| locate(f.load(Ordering::SeqCst)));
    let text = crash_info_str("rdashd", &CrashInfo::with_frames(line.trim_end(), frames));
    // The interrupted thread may hold the logger.
    logger.try_log_printf(&String::from_utf8_lossy(&text));
    let _ = std::io::stderr().write_all(&text);
    REPORTED.store(true, Ordering::SeqCst);
}
