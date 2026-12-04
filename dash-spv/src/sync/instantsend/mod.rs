mod manager;
mod progress;
#[cfg_attr(not(test), expect(dead_code, reason = "tests select the owner's verifier"))]
mod seam;
mod sync_manager;

pub use manager::InstantSendManager;
pub use progress::InstantSendProgress;
