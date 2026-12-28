//! The descriptor budget: Core's `-maxconnections` sizing against the raised limit, with the
//! descriptors of the node's RocksDB databases that Core's LevelDB does not hold (LevelDB maps its
//! table files and closes them; RocksDB reads them with `pread` and keeps directory handles).

use std::path::{Path, PathBuf};

use dash_args::ArgsManager;
use dashd_store::flatfile::HANDLE_CACHE;
use dashd_store::{DbSchema, MIN_TABLE_FILES, RocksConfig, directory_descriptors};

use super::consts::*;
use crate::{InitFailure, indexes};

/// The table files a small database keeps open, and an index gets before the rest is shared out.
const SMALL_SHARE: u32 = 54;

/// The table files the chainstate keeps open before the rest is shared out: a first sync of mainnet
/// had 479 at its peak, and 164 are left after it (block 2,593,153).
const CHAINSTATE_SHARE: u32 = 512;

/// The RPC connections that come before the peers' under a low limit.
const MIN_RPC_CONNECTIONS: u32 = 16;

/// The RPC connections that come before any database has more than its floor, unless they would
/// take more than half of what is left.
const RPC_FIRST: u32 = 128;

/// The descriptors no share gets, unless they would be more than a quarter of what RPC's first ones
/// leave: some files are in no share, and an iterator or a compaction can hold a table file beyond
/// its database's.
const SPARE: u32 = 64;

/// The RPC connections the limit is raised for, or the soft limit's number if that is higher.
const RPC_WANT: u32 = 2048;

/// A RocksDB database the node opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeDb {
    Chainstate,
    IsDb,
    QuorumDb,
    RecSigDb,
    #[cfg(feature = "dkg-runtime")]
    DkgDb,
    TxIndex,
    GovCollateral,
    AddressIndex,
    TimestampIndex,
    SpentIndex,
    BlockFilter,
    CoinStats,
}

impl NodeDb {
    const COUNT: usize = NodeDb::CoinStats as usize + 1;

    /// Every database, in the order of init's opens.
    pub const ALL: [NodeDb; NodeDb::COUNT] = [
        Self::Chainstate,
        Self::IsDb,
        Self::QuorumDb,
        Self::RecSigDb,
        #[cfg(feature = "dkg-runtime")]
        Self::DkgDb,
        Self::TxIndex,
        Self::GovCollateral,
        Self::AddressIndex,
        Self::TimestampIndex,
        Self::SpentIndex,
        Self::BlockFilter,
        Self::CoinStats,
    ];

    /// The indexes with rows of the whole chain, in the order of their table files on mainnet, most
    /// first: 431, 287, 82 and 37; the last two have a row for each block.
    const CHAIN_INDEXES: [NodeDb; 6] = [
        Self::AddressIndex,
        Self::SpentIndex,
        Self::TimestampIndex,
        Self::TxIndex,
        Self::BlockFilter,
        Self::CoinStats,
    ];

    /// Its directory in the network's data directory.
    pub fn dir(self, net_dir: &Path) -> PathBuf {
        match self {
            Self::Chainstate => net_dir.join(crate::chainstate::CHAINSTATE_DIR),
            Self::IsDb => net_dir.join(crate::instantsend::ISDB_DIR),
            Self::QuorumDb => net_dir.join(super::quorums::QUORUM_DB_DIR),
            Self::RecSigDb => net_dir.join(super::recsigs::RECSIG_DB_DIR),
            #[cfg(feature = "dkg-runtime")]
            Self::DkgDb => net_dir.join(super::quorums::DKG_DB_DIR),
            Self::TxIndex => indexes::txindex_dir(net_dir),
            Self::GovCollateral => indexes::govcollateral_dir(net_dir),
            Self::AddressIndex => indexes::addressindex_dir(net_dir),
            Self::TimestampIndex => indexes::timestampindex_dir(net_dir),
            Self::SpentIndex => indexes::spentindex_dir(net_dir),
            Self::BlockFilter => indexes::filter_index_dir(net_dir).join("db"),
            Self::CoinStats => indexes::coinstats_dir(net_dir).join("db"),
        }
    }

    pub fn schema(self) -> &'static DbSchema {
        match self {
            Self::Chainstate => &dashd_chainstate::store::CHAINSTATE_SCHEMA,
            Self::IsDb => &dashd_locks::is::db::SCHEMA,
            Self::QuorumDb => &dashd_quorums::QUORUMDB_SCHEMA,
            Self::RecSigDb => &dashd_quorums::RECSIGDB_SCHEMA,
            #[cfg(feature = "dkg-runtime")]
            Self::DkgDb => &dashd_quorums::DKGDB_SCHEMA,
            Self::TxIndex => &dashd_indexes::txindex::TXINDEX_DB,
            Self::GovCollateral => &dashd_indexes::govcollateral::GOVCOLLATERAL_DB,
            Self::AddressIndex => &dashd_indexes::addressindex_db::ADDRESSINDEX_DB,
            Self::TimestampIndex => &dashd_indexes::timestampindex::TIMESTAMPINDEX_DB,
            Self::SpentIndex => &dashd_indexes::spentindex::SPENTINDEX_DB,
            Self::BlockFilter => &dashd_indexes::blockfilter::data::BLOCKFILTER_DB,
            Self::CoinStats => &dashd_indexes::coinstats::data::COINSTATS_DB,
        }
    }

    /// The descriptors it needs beside its table files: its directories, and the filter index its
    /// cache of open filter files. Core's minimum has room for one such cache, the block files',
    /// and for the logs and locks of every database: 124 at most were open.
    fn other_files(self) -> i32 {
        let files = if matches!(self, Self::BlockFilter) {
            HANDLE_CACHE as i32
        } else {
            0
        };
        directory_descriptors(self.schema()) as i32 + files
    }

    /// The table files it keeps open given room. Core's LevelDB keeps up to `max_open_files` less
    /// its 10 other files in each table cache, at its default 1000 on 64-bit Unix (64, clipped to
    /// 74, on 32-bit); the node wants that 990 for the chainstate and the indexes of the whole
    /// chain, and its own 54 for the others: the proposal collateral index is 1 MiB on mainnet.
    /// A read in a file that isn't open opens it and reads its index first.
    // Core: dbwrapper.cpp:89-111 at the pin; leveldb/db/db_impl.cc:41, :102, :122-125
    fn want(self) -> u32 {
        match self {
            Self::Chainstate => 990,
            _ if Self::CHAIN_INDEXES.contains(&self) => 990,
            _ => SMALL_SHARE,
        }
    }

    /// The part of [`want`](Self::want) it gets before any index gets more.
    fn first_share(self) -> u32 {
        match self {
            Self::Chainstate => CHAINSTATE_SHARE,
            _ => SMALL_SHARE,
        }
    }
}

/// The databases the node opens with `args`: the chainstate first, then the others in the order
/// init opens them.
pub fn open_databases(args: &ArgsManager, filters: bool) -> Result<Vec<NodeDb>, InitFailure> {
    let mut dbs = vec![NodeDb::Chainstate, NodeDb::IsDb, NodeDb::QuorumDb, NodeDb::RecSigDb];
    #[cfg(feature = "dkg-runtime")]
    if crate::p2p::MasternodeRole::from_args(args).active()
        || args.get_bool_arg("-watchquorums", DEFAULT_WATCH_QUORUMS)?
    {
        dbs.push(NodeDb::DkgDb);
    }
    let indexes = [
        (NodeDb::TxIndex, args.get_bool_arg("-txindex", DEFAULT_TXINDEX)?),
        (NodeDb::GovCollateral, true),
        (NodeDb::AddressIndex, args.get_bool_arg("-addressindex", DEFAULT_ADDRESSINDEX)?),
        (NodeDb::TimestampIndex, args.get_bool_arg("-timestampindex", DEFAULT_TIMESTAMPINDEX)?),
        (NodeDb::SpentIndex, args.get_bool_arg("-spentindex", DEFAULT_SPENTINDEX)?),
        (NodeDb::BlockFilter, filters),
        (NodeDb::CoinStats, args.get_bool_arg("-coinstatsindex", DEFAULT_COINSTATSINDEX)?),
    ];
    dbs.extend(indexes.into_iter().filter_map(|(db, on)| on.then_some(db)));
    Ok(dbs)
}

/// Each open database's most open table files; `None` for one the budget does not cover.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TableFiles([Option<u32>; NodeDb::COUNT]);

impl TableFiles {
    pub fn get(&self, db: NodeDb) -> Option<u32> {
        self.0[db as usize]
    }
}

/// How one of the node's databases opens.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DbOpen {
    /// [`RocksConfig::table_files`].
    pub table_files: Option<u32>,
    /// `-forcecompactdb`, which Core reads in every `CDBWrapper`'s constructor.
    pub compact: bool,
}

impl DbOpen {
    /// The open of a database whose rows this start deletes after it, with `wipe`. Core deletes
    /// them before it opens, so its compaction never sees them.
    pub fn wiping(self, wipe: bool) -> DbOpen {
        DbOpen {
            compact: self.compact && !wipe,
            ..self
        }
    }

    /// [`RocksConfig`]'s defaults, opened this way, with two compactions at once at most: every
    /// database has its own threads, and only the chainstate's grow with the number of cores.
    pub fn config(self) -> RocksConfig {
        let default = RocksConfig::default();
        RocksConfig {
            table_files: self.table_files,
            compact_at_open: self.compact,
            max_background_jobs: default.max_background_jobs.min(3),
            ..default
        }
    }
}

/// How the node's databases open.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DbOpens {
    pub table_files: TableFiles,
    pub compact: bool,
}

impl DbOpens {
    pub fn get(&self, db: NodeDb) -> DbOpen {
        DbOpen {
            table_files: self.table_files.get(db),
            compact: self.compact,
        }
    }
}

/// What the budget settles: Core's `nFD` and `nMaxConnections`, the databases' table files and the
/// most RPC connections at once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FdBudget {
    pub fd: i32,
    pub max_connections: i32,
    pub table_files: TableFiles,
    pub rpc_connections: u32,
}

/// Core's sizing, in Core's `int` arithmetic, with the descriptors of `dbs`. The request adds what
/// the databases want; the connections give way to their floors (each database's
/// [`NodeDb::other_files`] and [`MIN_TABLE_FILES`]). The databases and the RPC connections take
/// what is left, but for [`SPARE`]: RPC a few, each database its first share, RPC up to half of the
/// rest, then the indexes what they want, the one with the most files first, and the chainstate;
/// what remains is RPC's. A caller beyond that waits, so no caller takes a file from a database.
/// `None` is Core's "Not enough file descriptors available.": fewer than Core's minimum plus the
/// floors.
///
/// `raise` is [`raise_file_descriptor_limit`](super::checks::raise_file_descriptor_limit). It
/// raises for the small shares first, then for the databases, then for RPC: a system can refuse a
/// limit under the hard one (macOS), and then the smaller one stays.
/// `fd_setsize` is `FD_SETSIZE` where the node does not poll.
// Core: init.cpp:1323-1342 at the pin
pub fn size_budget(
    user_max_connections: i32,
    bind: i32,
    dbs: &[NodeDb],
    fd_setsize: Option<i32>,
    mut raise: impl FnMut(i32) -> i32,
) -> Option<FdBudget> {
    let reserved = MIN_CORE_FILEDESCRIPTORS + MAX_ADDNODE_CONNECTIONS + NUM_FDS_MESSAGE_CAPTURE;
    let other_files: i32 = dbs.iter().map(|db| db.other_files()).sum();
    let floor = other_files + MIN_TABLE_FILES as i32 * dbs.len() as i32;
    let mut max_connections = user_max_connections.max(0);
    let rpc_want = (raise(0).max(0) as u32).max(RPC_WANT);
    let mut raise_for = |share: fn(NodeDb) -> u32, rpc: u32| {
        let files = dbs.iter().map(|&db| share(db) as i32).sum::<i32>();
        raise(
            max_connections
                .wrapping_add(reserved)
                .wrapping_add(bind)
                .wrapping_add(other_files + files + SPARE as i32)
                .saturating_add(rpc as i32),
        )
    };
    raise_for(NodeDb::first_share, RPC_FIRST);
    raise_for(NodeDb::want, RPC_FIRST);
    let fd = raise_for(NodeDb::want, rpc_want);
    let fd_max = fd_setsize.unwrap_or(fd);
    max_connections = max_connections
        .min(fd_max.wrapping_sub(bind).wrapping_sub(reserved).wrapping_sub(floor))
        .max(0);
    if fd < MIN_CORE_FILEDESCRIPTORS + floor {
        return None;
    }
    max_connections =
        max_connections.min(fd - bind - reserved - floor - MIN_RPC_CONNECTIONS as i32).max(0);
    let mut extra = (fd - max_connections - reserved - bind - floor).max(0) as u32;
    let rpc_first = RPC_FIRST.min((extra / 2).max(MIN_RPC_CONNECTIONS));
    let mut take = |share: &mut u32, upto: u32| {
        let more = extra.min(upto.saturating_sub(*share));
        extra -= more;
        *share += more;
        extra
    };
    let (mut rpc, mut table_files) = (0, TableFiles::default());
    let mut left = take(&mut rpc, rpc_first);
    left = take(&mut 0, SPARE.min(left / 4));
    for &db in dbs {
        left = take(table_files.0[db as usize].insert(MIN_TABLE_FILES), db.first_share());
    }
    let half = rpc + left / 2;
    take(&mut rpc, half.min(RPC_WANT));
    let then = NodeDb::CHAIN_INDEXES.into_iter().chain([NodeDb::Chainstate]);
    for db in then.filter(|db| dbs.contains(db)) {
        take(table_files.0[db as usize].get_or_insert(MIN_TABLE_FILES), db.want());
    }
    take(&mut rpc, u32::MAX);
    Some(FdBudget {
        fd,
        max_connections,
        table_files,
        rpc_connections: rpc.max(1),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_database_merges_with_two_threads_at_most() {
        let jobs = DbOpen::default().config().max_background_jobs;
        assert_eq!(jobs, RocksConfig::default().max_background_jobs.min(3));
    }

    /// Core's `RaiseFileDescriptorLimit` for a soft and a hard limit.
    // Core: util/fs_helpers.cpp:220-242 at the pin
    fn raise(soft: i32, hard: i32) -> impl Fn(i32) -> i32 {
        move |min_fd| {
            if soft < min_fd {
                min_fd.min(hard)
            } else {
                soft
            }
        }
    }

    /// Core's `nMaxConnections`, or `None` for its "Not enough file descriptors available.".
    // Core: init.cpp:1323-1342 at the pin
    fn core_connections(
        user: i32,
        bind: i32,
        fd_setsize: Option<i32>,
        raise: impl FnOnce(i32) -> i32,
    ) -> Option<i32> {
        let reserved = MIN_CORE_FILEDESCRIPTORS + MAX_ADDNODE_CONNECTIONS + NUM_FDS_MESSAGE_CAPTURE;
        let mut max = user.max(0);
        let fd = raise(max + reserved + bind);
        max = max.min(fd_setsize.unwrap_or(fd) - bind - reserved).max(0);
        if fd < MIN_CORE_FILEDESCRIPTORS {
            return None;
        }
        Some(max.min(fd - reserved))
    }

    const PLAIN: &[NodeDb] = &[
        NodeDb::Chainstate,
        NodeDb::IsDb,
        NodeDb::QuorumDb,
        NodeDb::RecSigDb,
        NodeDb::TxIndex,
        NodeDb::GovCollateral,
    ];

    /// The tests with it have the numbers of Unix: Windows has no limit to raise.
    #[cfg(unix)]
    fn shares(budget: &FdBudget, dbs: &[NodeDb]) -> Vec<u32> {
        dbs.iter().map(|&db| budget.table_files.get(db).unwrap()).collect()
    }

    #[cfg(unix)]
    #[test]
    fn a_low_limit_gives_connections_to_the_floors() {
        let budget = size_budget(125, 1, PLAIN, None, raise(300, 300)).unwrap();
        assert_eq!((budget.fd, budget.max_connections, budget.rpc_connections), (300, 31, 16));
        assert_eq!(shares(&budget, PLAIN), [10; 6]);
        assert_eq!(core_connections(125, 1, None, raise(300, 300)), Some(125));
    }

    #[cfg(unix)]
    #[test]
    fn a_raised_limit_gives_every_database_its_want() {
        let budget = size_budget(125, 1, PLAIN, None, raise(1024, 524288)).unwrap();
        assert_eq!((budget.fd, budget.max_connections, budget.rpc_connections), (4626, 125, 2048));
        assert_eq!(shares(&budget, PLAIN), [990, 54, 54, 54, 990, 54]);
        let budget = size_budget(125, 1, PLAIN, None, raise(1400, 1400)).unwrap();
        assert_eq!((budget.fd, budget.max_connections, budget.rpc_connections), (1400, 125, 182));
        assert_eq!(shares(&budget, PLAIN), [512, 54, 54, 54, 108, 54]);
        assert_eq!(budget.table_files.get(NodeDb::CoinStats), None);
    }

    #[cfg(unix)]
    #[test]
    fn no_index_goes_short_for_another() {
        let mut dbs = PLAIN.to_vec();
        dbs.extend([NodeDb::AddressIndex, NodeDb::TimestampIndex, NodeDb::SpentIndex]);
        let budget = size_budget(125, 1, &dbs, None, raise(1024, 524288)).unwrap();
        assert_eq!(shares(&budget, &dbs), [990, 54, 54, 54, 990, 54, 990, 990, 990]);
        let budget = size_budget(125, 1, &dbs, None, raise(2048, 2048)).unwrap();
        assert_eq!(budget.max_connections, 125);
        let mut files = shares(&budget, &dbs);
        assert!((55..990).contains(&files.remove(6)), "{files:?}");
        assert_eq!(files, [512, 54, 54, 54, 54, 54, 54, 54]);
        let budget = size_budget(125, 1, &dbs, None, raise(8192, 8192)).unwrap();
        let files = shares(&budget, &dbs);
        assert_eq!((files[6], files[8]), (990, 990), "{files:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_refused_raise_leaves_the_small_shares() {
        let capped = |cap: i32| {
            let mut soft = 256;
            move |min_fd: i32| {
                if min_fd <= cap {
                    soft = soft.max(min_fd);
                }
                soft
            }
        };
        let budget = size_budget(125, 1, PLAIN, None, capped(2000)).unwrap();
        assert_eq!((budget.fd, budget.max_connections, budget.rpc_connections), (1292, 125, 128));
        assert_eq!(shares(&budget, PLAIN), [512, 54, 54, 54, 54, 54]);
        let budget = size_budget(125, 1, PLAIN, None, capped(3000)).unwrap();
        assert_eq!((budget.fd, budget.max_connections, budget.rpc_connections), (2706, 125, 835));
        assert_eq!(shares(&budget, PLAIN), [512, 54, 54, 54, 761, 54]);
    }

    #[cfg(unix)]
    #[test]
    fn under_the_floors_is_core_s_error() {
        assert_eq!(size_budget(125, 1, PLAIN, None, raise(242, 242)), None);
        assert_eq!(core_connections(125, 1, None, raise(242, 242)), Some(82));
        for (user, fd) in [(0, 243), (125, 243), (125, 251), (0, 252), (125, 253)] {
            let budget = size_budget(user, 1, PLAIN, None, raise(fd, fd)).unwrap();
            assert_eq!((budget.fd, budget.max_connections), (fd, 0), "{user} {fd}");
            assert_eq!(shares(&budget, PLAIN), [10; 6], "{user} {fd}");
        }
        for (fd, peers, rpc) in [(243, 0, 1), (254, 0, 1), (260, 0, 7), (269, 0, 16), (270, 1, 16)]
        {
            let budget = size_budget(125, 1, PLAIN, None, raise(fd, fd)).unwrap();
            assert_eq!((budget.max_connections, budget.rpc_connections), (peers, rpc), "{fd}");
            assert_eq!(shares(&budget, PLAIN), [10; 6], "{fd}");
        }
    }

    /// The DKG database counts only where the node opens it: an active masternode (a non-empty
    /// `-masternodeblsprivkey`) or `-watchquorums`.
    #[cfg(feature = "dkg-runtime")]
    #[test]
    fn the_dkg_database_counts_only_where_it_opens() {
        let key = format!("-masternodeblsprivkey={}", "11".repeat(32));
        for (argv, dkg) in [
            (&[][..], false),
            (&["-masternodeblsprivkey="][..], false),
            (&["-masternodeblsprivkey=", "-watchquorums=1"][..], true),
            (&["-watchquorums=1"][..], true),
            (&[key.as_str()][..], true),
        ] {
            let dbs = open_databases(&crate::init::test_args(argv), false).unwrap();
            assert_eq!(dbs.contains(&NodeDb::DkgDb), dkg, "{argv:?}");
        }
    }

    /// Never more connections than Core, and never fewer than none; a refusal only under Core's
    /// minimum plus the floors; Core's count wherever the node polls and the limit covers the
    /// request; where the floors fit beside Core's reserve, the connections of both kinds, the
    /// reserve and the databases within the limit, all of it given out but for [`SPARE`], RPC's 16
    /// places first; and, where the limit covers the request, room for as many RPC connections as the
    /// soft limit has beside Core's reserve and peers.
    #[test]
    fn connections_never_above_core_s() {
        let all = [
            NodeDb::Chainstate,
            NodeDb::IsDb,
            NodeDb::QuorumDb,
            NodeDb::RecSigDb,
            #[cfg(feature = "dkg-runtime")]
            NodeDb::DkgDb,
            NodeDb::TxIndex,
            NodeDb::GovCollateral,
            NodeDb::AddressIndex,
            NodeDb::TimestampIndex,
            NodeDb::SpentIndex,
            NodeDb::BlockFilter,
            NodeDb::CoinStats,
        ];
        let reserved = MIN_CORE_FILEDESCRIPTORS + MAX_ADDNODE_CONNECTIONS + NUM_FDS_MESSAGE_CAPTURE;
        let mut rows = 0;
        for dbs in [PLAIN, &all[..]] {
            let floors: i32 = dbs.iter().map(|&db| 10 + db.other_files()).sum();
            let want: i32 = dbs.iter().map(|&db| db.want() as i32 + db.other_files()).sum();
            let in_use = |budget: &FdBudget| -> i32 {
                dbs.iter()
                    .map(|&db| budget.table_files.get(db).unwrap() as i32 + db.other_files())
                    .sum()
            };
            for fd_setsize in [None, Some(1024)] {
                for user in [-5, 0, 8, 125, 1000, 10000] {
                    for bind in [1, 3] {
                        let least =
                            user.max(0) + reserved + bind + want + (SPARE + RPC_WANT) as i32;
                        let check = |soft: i32, hard: i32| {
                            let case = format!("{fd_setsize:?} {user} {bind} {soft} {hard}");
                            let request = least + (soft - RPC_WANT as i32).max(0);
                            let fd = raise(soft, hard)(request);
                            let core = core_connections(user, bind, fd_setsize, raise(soft, hard));
                            let Some(ours) =
                                size_budget(user, bind, dbs, fd_setsize, raise(soft, hard))
                            else {
                                assert!(fd < MIN_CORE_FILEDESCRIPTORS + floors, "{case}: refused");
                                return;
                            };
                            assert_eq!(ours.fd, fd, "{case}");
                            assert!(ours.max_connections >= 0, "{case}");
                            let core = core.expect("Core starts wherever rdashd does");
                            assert!(ours.max_connections <= core, "{case}");
                            if fd_setsize.is_none() && fd >= request {
                                assert_eq!(ours.max_connections, core, "{case}");
                            }
                            let rpc = ours.rpc_connections as i32;
                            assert!(rpc >= 1, "{case}");
                            if fd >= request {
                                let beside = user.max(0) + reserved + bind;
                                assert!(
                                    rpc >= (RPC_WANT as i32).max(soft - beside),
                                    "{case}: {rpc}"
                                );
                            }
                            if fd > reserved + bind + floors {
                                let used =
                                    ours.max_connections + rpc + reserved + bind + in_use(&ours);
                                assert!(
                                    (0..=SPARE as i32).contains(&(fd - used)),
                                    "{case}: {used}"
                                );
                                assert!(rpc >= (fd - reserved - bind - floors).min(16), "{case}");
                            }
                        };
                        for soft in [64, 150, 256, 300, 1024, 4096] {
                            for hard in [soft, 2048, 524288] {
                                check(soft, hard);
                                rows += 1;
                            }
                        }
                        for limit in [least - 1, least, least + 1] {
                            check(1024, limit);
                            rows += 1;
                        }
                    }
                }
            }
        }
        assert_eq!(rows, 2 * 2 * 6 * 2 * (6 * 3 + 3));
    }
}
