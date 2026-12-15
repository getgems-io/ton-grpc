pub mod client;
mod discover;
mod registry;
mod request;
mod router;
mod shard_bounds;
mod shard_prefix;

use ton_tower::response::BlockIdExt;

pub use client::RoutedClient;
pub(crate) use router::Candidates;
pub use router::Router;

pub type Seqno = i32;
pub type ChainId = i32;
pub type ShardId = (i32, i64);

pub fn shard_id_of(block_id: &BlockIdExt) -> ShardId {
    (block_id.workchain, block_id.shard)
}

pub trait ToRoute {
    fn to_route(&self) -> Route;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Block { chain: i32, criteria: BlockCriteria },
    Latest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockCriteria {
    Seqno { shard: i64, seqno: i32 },
    LogicalTime { address: [u8; 32], lt: i64 },
}

pub trait Routed {
    /// Subscribe before reading the block ranges so concurrent updates are observed.
    fn route_changed(&self) -> Option<tokio::sync::futures::OwnedNotified> {
        None
    }

    fn contains(&self, chain: &i32, criteria: &BlockCriteria) -> bool;
    fn contains_not_available(&self, chain: &i32, criteria: &BlockCriteria) -> bool;
    fn last_seqno(&self) -> Option<i32>;
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Discovery(std::sync::Arc<dyn std::error::Error + Send + Sync>),
    #[error("route is not available at this moment")]
    RouteNotAvailable,
    #[error("route is unknown")]
    RouteUnknown,
}

pub fn choose<'a, S, I>(route: &Route, from: I) -> Result<Vec<S>, Error>
where
    S: Routed + Clone + 'a,
    I: IntoIterator<Item = &'a S>,
{
    let nodes = select(route, from.into_iter().map(|node| (node, node)))?;
    Ok(nodes.into_iter().cloned().collect())
}

// The pool collects indices into a shared snapshot. The public choose API can
// also accept arbitrary iterators, so it collects references instead.
fn select<'a, S: Routed + 'a, K>(
    route: &Route,
    from: impl Iterator<Item = (K, &'a S)>,
) -> Result<Vec<K>, Error> {
    let mut selected = Vec::new();
    let mut known = false;
    match route {
        Route::Block { chain, criteria } => {
            for (key, node) in from {
                if node.contains(chain, criteria) {
                    selected.push(key);
                } else if selected.is_empty() && !known {
                    known = node.contains_not_available(chain, criteria);
                }
            }
        }
        Route::Latest => {
            let mut latest = None;
            for (key, node) in from {
                let Some(seqno) = node.last_seqno() else {
                    continue;
                };
                if Some(seqno) > latest {
                    latest = Some(seqno);
                    selected.clear();
                }
                if Some(seqno) == latest {
                    selected.push(key);
                }
            }
        }
    }

    if !selected.is_empty() {
        Ok(selected)
    } else if known {
        Err(Error::RouteNotAvailable)
    } else {
        Err(Error::RouteUnknown)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ton_tower::response::BlockHeader;

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct StubRouted {
        contains: bool,
        contains_not_available: bool,
        last_seqno: Option<i32>,
    }

    impl Routed for StubRouted {
        fn contains(&self, _: &i32, _: &BlockCriteria) -> bool {
            self.contains
        }
        fn contains_not_available(&self, _: &i32, _: &BlockCriteria) -> bool {
            self.contains_not_available
        }
        fn last_seqno(&self) -> Option<i32> {
            self.last_seqno
        }
    }

    #[test]
    fn given_routed_is_empty() {
        let route = Route::Latest;
        let from: Vec<StubRouted> = Vec::new();

        let result = choose(&route, &from).unwrap_err();

        assert!(matches!(result, Error::RouteUnknown));
    }

    #[test]
    fn given_block_available() {
        let route = Route::Block {
            chain: 1,
            criteria: BlockCriteria::LogicalTime {
                address: [0; 32],
                lt: 100,
            },
        };
        let routed = StubRouted {
            contains: true,
            contains_not_available: true,
            last_seqno: None,
        };
        let from = vec![routed.clone()];

        let result = choose(&route, &from).unwrap();

        assert_eq!(result, vec![routed]);
    }

    #[test]
    fn given_block_unknown() {
        let route = Route::Block {
            chain: 1,
            criteria: BlockCriteria::LogicalTime {
                address: [0; 32],
                lt: 100,
            },
        };
        let from = vec![StubRouted {
            contains: false,
            contains_not_available: false,
            last_seqno: None,
        }];

        let result = choose(&route, &from).unwrap_err();

        assert!(matches!(result, Error::RouteUnknown));
    }

    #[test]
    fn given_block_not_available() {
        let route = Route::Block {
            chain: 1,
            criteria: BlockCriteria::LogicalTime {
                address: [0; 32],
                lt: 100,
            },
        };
        let from = vec![
            StubRouted {
                contains: false,
                contains_not_available: true,
                last_seqno: None,
            },
            StubRouted {
                contains: false,
                contains_not_available: false,
                last_seqno: None,
            },
        ];

        let result = choose(&route, &from).unwrap_err();

        assert!(matches!(result, Error::RouteNotAvailable));
    }

    #[test]
    fn route_latest_picks_max_seqno() {
        let route = Route::Latest;
        let from = vec![
            StubRouted {
                contains: false,
                contains_not_available: true,
                last_seqno: Some(70),
            },
            StubRouted {
                contains: false,
                contains_not_available: true,
                last_seqno: Some(100),
            },
            StubRouted {
                contains: false,
                contains_not_available: true,
                last_seqno: Some(50),
            },
        ];

        let result = choose(&route, &from).unwrap();

        assert_eq!(
            result,
            vec![StubRouted {
                contains: false,
                contains_not_available: true,
                last_seqno: Some(100),
            }]
        );
    }

    pub(super) fn header(seqno: i32) -> BlockHeader {
        let start_lt = i64::from(seqno) * 10;
        BlockHeader {
            id: BlockIdExt {
                workchain: -1,
                shard: i64::MIN,
                seqno,
                root_hash: String::new(),
                file_hash: String::new(),
            },
            start_lt,
            end_lt: start_lt + 9,
            global_id: 0,
            version: 0,
            flags: 0,
            after_merge: false,
            after_split: false,
            before_split: false,
            want_merge: false,
            want_split: false,
            validator_list_hash_short: 0,
            catchain_seqno: 0,
            min_ref_mc_seqno: 0,
            is_key_block: false,
            prev_key_block_seqno: 0,
            gen_utime: 0,
            vert_seqno: 0,
            prev_blocks: Vec::new(),
        }
    }
}
