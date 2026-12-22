//! The FFI dashd suite of `dashd_sync`, with the client on the router (`__router`).

#[path = "../dashd_sync/callbacks.rs"]
mod callbacks;
#[path = "../dashd_sync/context.rs"]
mod context;
#[path = "../dashd_sync/tests_basic.rs"]
mod tests_basic;
#[path = "../dashd_sync/tests_callback.rs"]
mod tests_callback;
#[path = "../dashd_sync/tests_restart.rs"]
mod tests_restart;
#[path = "../dashd_sync/tests_transaction.rs"]
mod tests_transaction;
