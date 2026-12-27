//! The node's warnings (`warnings.cpp`), which `dashd-node` provides: the `warnings` field of
//! `getblockchaininfo`, `getnetworkinfo` and `getmininginfo` (RP1a's commands, BL-175).

use std::sync::Arc;

use crate::UniValue;

/// Core's `GetWarnings`, which the commands read.
pub trait NodeWarnings: Send + Sync {
    /// Every warning that applies, in Core's order.
    fn get_warnings(&self) -> Vec<String>;
}

/// The `warnings` field of the commands that have one.
#[derive(Clone)]
pub struct RpcWarnings {
    pub node: Arc<dyn NodeWarnings>,
    /// `IsDeprecatedRPCEnabled("warnings")`: only the last warning, as a string.
    pub deprecated: bool,
}

impl RpcWarnings {
    /// Core's `GetNodeWarnings`.
    // Core: rpc/util.cpp:1336-1348
    pub fn to_json(&self) -> UniValue {
        let mut all = self.node.get_warnings();
        if self.deprecated {
            return all.pop().unwrap_or_default().into();
        }
        UniValue::Arr(all.into_iter().map(UniValue::from).collect())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A node with these warnings.
    pub(crate) struct Fixed(pub &'static [&'static str]);

    impl NodeWarnings for Fixed {
        fn get_warnings(&self) -> Vec<String> {
            self.0.iter().map(|&w| w.to_owned()).collect()
        }
    }

    impl Fixed {
        /// The field as it is without `-nodeprecatedrpc`.
        pub(crate) fn rpc(self) -> RpcWarnings {
            RpcWarnings {
                node: Arc::new(self),
                deprecated: true,
            }
        }
    }

    // Core: rpc/util.cpp:1336-1348
    #[test]
    fn the_field_is_the_last_warning_or_all_of_them() {
        for (all, last, list) in [
            (&[][..], r#""""#, "[]"),
            (&["one"], r#""one""#, r#"["one"]"#),
            (&["one", "two"], r#""two""#, r#"["one","two"]"#),
        ] {
            let mut warnings = Fixed(all).rpc();
            assert_eq!(warnings.to_json().write(), last);
            warnings.deprecated = false;
            assert_eq!(warnings.to_json().write(), list);
        }
    }
}
