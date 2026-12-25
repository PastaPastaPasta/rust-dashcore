//! Core's `setinstantsendworkeractive` (regtest only): stops or resumes the InstantSend worker's
//! fetch of received locks, so that a test can queue several for one batch.

use std::sync::Arc;

use dash_rpc_spec::{ArgType, Class, Fallback, Gating, RpcArg, RpcCommand};

use crate::protocol::{RPC_INTERNAL_ERROR, RpcError};
use crate::request::param;
use crate::server::{Command, RpcServer};

/// Not in the generated table yet, which is v24.0's.
static SPEC: RpcCommand = RpcCommand {
    name: "setinstantsendworkeractive",
    category: "hidden",
    whitelist_name: "setinstantsendworkeractive",
    gating: Gating::Always,
    class: Class::Must,
    args: &[RpcArg {
        names: "state",
        ty: ArgType::Bool,
        fallback: Fallback::Required,
        skip_type_check: false,
        hidden: false,
        inner: &[],
    }],
    help: "setinstantsendworkeractive state\n\nDisable/enable fetching of pending InstantSend \
           locks by the InstantSend worker thread.\nWhile disabled, received locks stay queued and \
           are verified together once re-enabled.\n\nArguments:\n1. state    (boolean, required) \
           true to enable fetching, false to disable\n\nResult:\ntrue|false    (boolean) The value \
           that was passed in\n",
};

/// Registers `setinstantsendworkeractive` on `server`. `set` passes the flag to the InstantSend
/// manager and answers whether there is one.
// Core: v24.1.0-rc.3 src/rpc/rawtransaction.cpp:2114-2137
pub fn register_is_worker_command(
    server: &RpcServer,
    set: impl Fn(bool) -> bool + Send + Sync + 'static,
) {
    let control = Arc::clone(server.control());
    server.append_command(Command::with_spec(&SPEC, move |r| {
        if !control.is_mockable_chain() {
            return Err(RpcError::Runtime(
                "setinstantsendworkeractive is for regression testing (-regtest mode) only.".into(),
            ));
        }
        let active = param(&r.params, 0).get_bool()?;
        if !set(active) {
            return Err(RpcError::new(RPC_INTERNAL_ERROR, "Node InstantSend manager not found"));
        }
        Ok(active.into())
    }));
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::Ordering;

    use super::*;
    use crate::UniValue;
    use crate::request::JsonRpcRequest;
    use crate::testutil::FakeControl;

    fn call(regtest: bool, manager: bool, params: &str) -> (Result<UniValue, String>, Vec<bool>) {
        let control = FakeControl::default();
        control.main_chain.store(!regtest, Ordering::SeqCst);
        let server = RpcServer::new(Arc::new(control));
        let sets = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&sets);
        register_is_worker_command(&server, move |active| {
            seen.lock().unwrap().push(active);
            manager
        });
        server.start();
        server.set_warmup_finished();
        let reply = server.execute(&JsonRpcRequest {
            method: "setinstantsendworkeractive".into(),
            params: UniValue::read(params.as_bytes()).unwrap(),
            ..Default::default()
        });
        let sets = sets.lock().unwrap().clone();
        (reply.map_err(|e| e.to_object().write()), sets)
    }

    #[test]
    fn the_flag_reaches_the_manager_and_is_the_reply() {
        for active in [false, true] {
            let (reply, sets) = call(true, true, &format!("[{active}]"));
            assert_eq!(reply, Ok(active.into()));
            assert_eq!(sets, [active]);
        }
    }

    #[test]
    fn off_regtest_or_without_a_manager_it_is_refused() {
        let (reply, sets) = call(false, true, "[false]");
        assert_eq!(
            reply.unwrap_err(),
            r#"{"code":-1,"message":"setinstantsendworkeractive is for regression testing (-regtest mode) only."}"#
        );
        assert!(sets.is_empty());
        let (reply, _) = call(true, false, "[false]");
        assert_eq!(
            reply.unwrap_err(),
            r#"{"code":-32603,"message":"Node InstantSend manager not found"}"#
        );
    }
}
