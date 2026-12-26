//! Core's `InitParameterInteraction`: options that soft-set others.

use dash_args::{ArgsManager, RuntimeError};

use super::consts::*;
use crate::logging::Logger;

/// Core's `Network` as `ParseNetwork` returns it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Network {
    Unroutable,
    Ipv4,
    Ipv6,
    Onion,
    I2p,
    Cjdns,
}

/// Core's `ParseNetwork`: case-insensitive; `tor` is `onion` with a deprecation line.
// Core: netbase.cpp:99-115
pub fn parse_network(logger: &Logger, net: &str) -> Network {
    match net.to_ascii_lowercase().as_str() {
        "ipv4" => Network::Ipv4,
        "ipv6" => Network::Ipv6,
        "onion" => Network::Onion,
        "tor" => {
            logger.log_printf("Warning: net name 'tor' is deprecated and will be removed in the future. You should use 'onion' instead.\n");
            Network::Onion
        }
        "i2p" => Network::I2p,
        "cjdns" => Network::Cjdns,
        _ => Network::Unroutable,
    }
}

/// Core's `InitParameterInteraction`: each soft-set that takes effect logs a line.
// Core: init.cpp:1000-1101
pub fn init_parameter_interaction(args: &ArgsManager, logger: &Logger) -> Result<(), RuntimeError> {
    let soft_set = |arg: &str, value: bool, why: &str, shown: &str| {
        if args.soft_set_bool_arg(arg, value) {
            logger.log_printf(&format!(
                "InitParameterInteraction: parameter interaction: {why} -> setting {arg}={shown}\n"
            ));
        }
    };

    // rdashd: an SPV node takes no inbound connections and keeps no blocks, so no transaction
    // index, and governance (which reads collateral through it) is not validated (SB0 P8). These
    // come first, so no soft-set of Core's turns listening on.
    if args.get_bool_arg("-spv", false)? {
        soft_set("-listen", false, "-spv set", "0");
        soft_set("-txindex", false, "-spv set", "0");
        soft_set("-disablegovernance", true, "-spv set", "1");
    }

    // An explicit binding address listens even with -connect or -proxy.
    if args.is_arg_set("-bind") {
        soft_set("-listen", true, "-bind set", "1");
    }
    if args.is_arg_set("-whitebind") {
        soft_set("-listen", true, "-whitebind set", "1");
    }

    if args.is_arg_set("-connect")
        || args.get_int_arg("-maxconnections", DEFAULT_MAX_PEER_CONNECTIONS)? <= 0
    {
        soft_set("-dnsseed", false, "-connect or -maxconnections=0 set", "0");
        soft_set("-listen", false, "-connect or -maxconnections=0 set", "0");
    }

    let proxy = args.get_arg("-proxy", "")?;
    if !proxy.is_empty() && proxy != "0" {
        for arg in ["-listen", "-natpmp", "-discover"] {
            soft_set(arg, false, "-proxy set", "0");
        }
    }

    if !args.get_bool_arg("-listen", DEFAULT_LISTEN)? {
        for arg in ["-natpmp", "-discover", "-listenonion", "-i2pacceptincoming"] {
            soft_set(arg, false, "-listen=0", "0");
        }
    }

    if args.is_arg_set("-externalip") {
        soft_set("-discover", false, "-externalip set", "0");
    }

    if args.get_bool_arg("-blocksonly", DEFAULT_BLOCKSONLY)? {
        soft_set("-whitelistrelay", false, "-blocksonly=1", "0");
        let size = DEFAULT_BLOCKSONLY_MAX_MEMPOOL_SIZE_MB.to_string();
        if args.soft_set_arg("-maxmempool", &size) {
            logger.log_printf(&format!(
                "InitParameterInteraction: parameter interaction: -blocksonly=1 -> setting -maxmempool={size}\n"
            ));
        }
    }

    if args.get_bool_arg("-whitelistforcerelay", DEFAULT_WHITELISTFORCERELAY)? {
        soft_set("-whitelistrelay", true, "-whitelistforcerelay=1", "1");
    }

    if args.is_arg_set("-onlynet") {
        // `std::any_of` stops at the first clearnet network, as does `any`.
        let clearnet_reachable = args
            .get_args("-onlynet")?
            .iter()
            .any(|net| matches!(parse_network(logger, net), Network::Ipv4 | Network::Ipv6));
        if !clearnet_reachable {
            soft_set("-dnsseed", false, "-onlynet excludes IPv4 and IPv6", "0");
        }
    }

    let prune = args.get_int_arg("-prune", 0)?;
    if prune > 0 {
        // Core: v24.1.0-rc.3 init.cpp:1111-1116
        soft_set("-txindex", false, &format!("-prune={prune}"), "false");
    }

    if args.is_arg_set("-masternodeblsprivkey") {
        let why = "-masternodeblsprivkey set";
        soft_set("-disablewallet", true, why, "1");
        // Block filters for masternodes improve network services.
        soft_set("-peerblockfilters", true, why, "1");
        if args.soft_set_arg("-blockfilterindex", "basic") {
            logger.log_printf(&format!(
                "InitParameterInteraction: parameter interaction: {why} -> setting -blockfilterindex=basic\n"
            ));
        }
    }

    replace_upnp(args, logger)
}

/// `-upnp` stands for `-natpmp`, with a warning: in `settings.json`, which is rewritten, and as
/// an argument or in the config file.
// Core: v24.1.0-rc.3 init.cpp:1131-1155
fn replace_upnp(args: &ArgsManager, logger: &Logger) -> Result<(), RuntimeError> {
    let settings_changed = args.lock_settings(|settings| {
        let Some(upnp) = settings.rw_settings.remove("upnp") else {
            return false;
        };
        if !settings.rw_settings.contains_key("natpmp") {
            logger.log_warning(&format!(
                "Adding \"natpmp\": {} to settings.json to replace obsolete \"upnp\" setting\n",
                upnp.write()
            ));
            settings.rw_settings.insert("natpmp".to_owned(), upnp);
        }
        logger.log_warning("Removing obsolete \"upnp\" setting from settings.json\n");
        true
    });
    if settings_changed {
        args.write_settings_file(None, false)?;
    }
    if let Some(upnp) = args.get_bool_arg_opt("-upnp")? {
        let substitute = if args.soft_set_bool_arg("-natpmp", upnp) {
            format!(" Substituting '-natpmp={upnp}'.")
        } else {
            String::new()
        };
        logger.log_warning(&format!(
            "Option '-upnp={upnp}' is given but UPnP support was dropped.{substitute}\n"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::init::{TestArgs, test_args, test_logger};

    fn interact(argv: &[&str]) -> (TestArgs, Vec<String>) {
        let args = test_args(argv);
        let (logger, lines) = test_logger();
        init_parameter_interaction(&args, &logger).unwrap();
        let lines = lines.lock().unwrap().clone();
        (args, lines)
    }

    #[test]
    fn connect_disables_seeding_and_listening_and_what_follows() {
        let (args, lines) = interact(&["-connect=127.0.0.1"]);
        assert!(!args.get_bool_arg("-dnsseed", true).unwrap());
        assert!(!args.get_bool_arg("-listen", true).unwrap());
        assert!(!args.get_bool_arg("-discover", true).unwrap());
        let p = "InitParameterInteraction: parameter interaction: ";
        assert_eq!(
            lines,
            [
                format!("{p}-connect or -maxconnections=0 set -> setting -dnsseed=0\n"),
                format!("{p}-connect or -maxconnections=0 set -> setting -listen=0\n"),
                format!("{p}-listen=0 -> setting -natpmp=0\n"),
                format!("{p}-listen=0 -> setting -discover=0\n"),
                format!("{p}-listen=0 -> setting -listenonion=0\n"),
                format!("{p}-listen=0 -> setting -i2pacceptincoming=0\n"),
            ]
        );
    }

    #[test]
    fn upnp_stands_for_natpmp() {
        let warning = "Option '-upnp=true' is given but UPnP support was dropped.";
        let (args, lines) = interact(&["-upnp"]);
        assert!(args.get_bool_arg("-natpmp", false).unwrap());
        assert_eq!(lines, [format!("[warning] {warning} Substituting '-natpmp=true'.\n")]);

        let (args, lines) = interact(&["-upnp", "-natpmp=0"]);
        assert!(!args.get_bool_arg("-natpmp", true).unwrap());
        assert_eq!(lines, [format!("[warning] {warning}\n")]);

        // `-listen=0` came first and holds.
        let (args, lines) = interact(&["-upnp", "-listen=0"]);
        assert!(!args.get_bool_arg("-natpmp", true).unwrap());
        assert_eq!(lines.last().unwrap(), &format!("[warning] {warning}\n"));

        let (args, lines) = interact(&["-noupnp"]);
        assert!(!args.get_bool_arg("-natpmp", true).unwrap());
        assert!(lines[0].contains("'-upnp=false'") && lines[0].contains("'-natpmp=false'"));
    }

    #[test]
    fn upnp_in_the_settings_file_becomes_natpmp() {
        let adding = "[warning] Adding \"natpmp\": true to settings.json to replace obsolete \"upnp\" setting\n";
        let removing = "[warning] Removing obsolete \"upnp\" setting from settings.json\n";
        let run = |saved: &str| {
            let args = test_args(&[]);
            let path = args.get_settings_path(false, false).unwrap().unwrap();
            std::fs::write(&path, saved).unwrap();
            assert!(args.read_settings_file(None).unwrap());
            let (logger, lines) = test_logger();
            init_parameter_interaction(&args, &logger).unwrap();
            let saved = std::fs::read_to_string(&path).unwrap();
            let lines = lines.lock().unwrap().clone();
            (args.get_bool_arg("-natpmp", false).unwrap(), saved, lines)
        };
        let (on, saved, lines) = run(r#"{"upnp": true, "server": true}"#);
        assert!(on && !saved.contains("upnp") && saved.contains("server"), "{saved}");
        assert!(saved.contains(r#""natpmp": true"#), "{saved}");
        assert_eq!(lines, [adding, removing]);

        // An explicit `natpmp` wins.
        let (on, saved, lines) = run(r#"{"upnp": true, "natpmp": false}"#);
        assert!(!on && !saved.contains("upnp") && saved.contains(r#""natpmp": false"#), "{saved}");
        assert_eq!(lines, [removing]);

        let unchanged = r#"{"natpmp": true}"#;
        assert_eq!(run(unchanged), (true, unchanged.to_owned(), Vec::new()));
    }

    #[test]
    fn explicit_settings_are_kept() {
        let (args, lines) = interact(&["-bind=127.0.0.1", "-connect=127.0.0.1", "-listen=0"]);
        assert!(!args.get_bool_arg("-listen", true).unwrap());
        assert!(lines.iter().all(|l| !l.contains("setting -listen=")), "{lines:?}");
    }

    /// Core's default relays transactions, so no argument soft-sets nothing (BL-330).
    // Core: net.h:124, init.cpp:1061-1068
    #[test]
    fn the_default_relays_and_soft_sets_nothing() {
        let (args, lines) = interact(&[]);
        assert!(!args.is_arg_set("-whitelistrelay"));
        assert!(!args.is_arg_set("-maxmempool"));
        assert!(lines.is_empty(), "{lines:?}");
    }

    /// `-blocksonly` turns `-whitelistrelay` off and the mempool down to 5 MB, with Core's lines.
    // Core: init.cpp:1061-1068
    #[test]
    fn blocks_only_soft_sets_whitelistrelay_and_maxmempool() {
        let (args, lines) = interact(&["-blocksonly"]);
        assert!(!args.get_bool_arg("-whitelistrelay", true).unwrap());
        assert_eq!(args.get_arg("-maxmempool", "").unwrap(), "5");
        let p = "InitParameterInteraction: parameter interaction: -blocksonly=1 -> setting";
        assert_eq!(lines, [format!("{p} -whitelistrelay=0\n"), format!("{p} -maxmempool=5\n")]);
        let (args, lines) = interact(&["-blocksonly", "-maxmempool=50", "-whitelistrelay"]);
        assert_eq!(args.get_arg("-maxmempool", "").unwrap(), "50");
        assert!(args.get_bool_arg("-whitelistrelay", false).unwrap());
        assert!(lines.is_empty(), "{lines:?}");
    }

    #[test]
    fn blocksonly_prune_and_masternode() {
        let (args, lines) = interact(&["-blocksonly", "-prune=550", "-masternodeblsprivkey=00"]);
        assert_eq!(args.get_arg("-maxmempool", "").unwrap(), "5");
        assert!(!args.is_arg_set("-disablegovernance"));
        assert!(!args.get_bool_arg("-txindex", true).unwrap());
        assert_eq!(args.get_arg("-blockfilterindex", "").unwrap(), "basic");
        assert!(lines.iter().any(|l| l.ends_with("-prune=550 -> setting -txindex=false\n")));
        assert!(lines.iter().any(|l| l.ends_with("-blocksonly=1 -> setting -maxmempool=5\n")));
    }

    #[test]
    fn onlynet_without_clearnet_disables_seeding_and_tor_is_deprecated() {
        let (args, lines) = interact(&["-onlynet=TOR"]);
        assert!(!args.get_bool_arg("-dnsseed", true).unwrap());
        assert!(lines[0].starts_with("Warning: net name 'tor' is deprecated"));
        let (args, _) = interact(&["-onlynet=onion", "-onlynet=IPv6"]);
        assert!(args.get_bool_arg("-dnsseed", true).unwrap());
    }

    /// `-spv` turns off listening, the transaction index and governance before any of Core's
    /// soft-sets, so `-bind` turns listening on no more and Core's `-listen=0` soft-sets follow.
    /// None of them is the user's setting, and `-spv=0` sets none.
    #[test]
    fn spv_soft_sets_come_first() {
        let (args, lines) = interact(&["-spv", "-bind=127.0.0.1", "-connect=127.0.0.1"]);
        assert!(!args.get_bool_arg("-listen", true).unwrap());
        assert!(!args.get_bool_arg("-txindex", true).unwrap());
        assert!(args.get_bool_arg("-disablegovernance", false).unwrap());
        let p = "InitParameterInteraction: parameter interaction: ";
        let want: Vec<_> = [
            "-spv set -> setting -listen=0",
            "-spv set -> setting -txindex=0",
            "-spv set -> setting -disablegovernance=1",
            "-connect or -maxconnections=0 set -> setting -dnsseed=0",
            "-listen=0 -> setting -natpmp=0",
            "-listen=0 -> setting -discover=0",
            "-listen=0 -> setting -listenonion=0",
            "-listen=0 -> setting -i2pacceptincoming=0",
        ]
        .iter()
        .map(|l| format!("{p}{l}\n"))
        .collect();
        assert_eq!(lines, want);
        for soft in ["-listen", "-txindex", "-disablegovernance", "-dnsseed"] {
            assert!(args.is_arg_set(soft) && !args.is_arg_set_by_user(soft), "{soft}");
        }

        let (args, lines) = interact(&["-spv=0"]);
        assert!(!args.is_arg_set("-txindex"));
        assert!(!args.is_arg_set("-disablegovernance"));
        assert!(lines.is_empty(), "{lines:?}");
    }

    /// `-spv -bind` is refused for `-bind`: the user did not set `-listen`, and `-spv` soft-sets
    /// it off before `-bind` would turn it on.
    #[test]
    fn spv_with_bind_gets_the_bind_refusal() {
        let (args, _) = interact(&["-spv", "-bind=127.0.0.1"]);
        let Err(crate::InitFailure::Error(e)) = crate::init::spv_preempt(&args) else {
            panic!("-bind is refused");
        };
        assert_eq!(e, "-bind cannot be used with -spv: an SPV node takes no inbound connections.");
        assert!(!args.get_bool_arg("-listen", true).unwrap());
        assert!(!args.is_arg_set_by_user("-listen"));
    }
}
