use crate::pool::Nodes;
use crate::route::{Error, Route, Routed, select};
use std::sync::Arc;

/// Selects nodes synchronously from one snapshot of their current block ranges.
#[derive(Clone)]
pub struct Router<S> {
    pub(crate) nodes: Nodes<S>,
}

pub(crate) struct Candidates<S> {
    nodes: Arc<[S]>,
    indices: Vec<usize>,
}

impl<S: Clone> Candidates<S> {
    /// Sample without replacement, cloning only nodes we probe for readiness.
    pub(crate) fn draw(&mut self) -> Option<S> {
        if self.indices.is_empty() {
            return None;
        }
        let index = self
            .indices
            .swap_remove(fastrand::usize(..self.indices.len()));
        Some(self.nodes[index].clone())
    }
}

impl<S> Router<S> {
    pub fn new(nodes: impl Into<Arc<[S]>>) -> Self {
        Self {
            nodes: Nodes::Fixed(nodes.into()),
        }
    }
}

impl<S: Routed + Clone> Router<S> {
    /// Unknown blocks fall back to the latest nodes. Known blocks that are
    /// still syncing return [`Error::RouteNotAvailable`] so callers can retry.
    pub fn route(&self, route: Route) -> Result<Vec<S>, Error> {
        let Candidates { nodes, indices } = self.candidates(route)?.ok_or(Error::RouteUnknown)?;
        Ok(indices
            .into_iter()
            .map(|index| nodes[index].clone())
            .collect())
    }

    pub(crate) fn candidates(&self, route: Route) -> Result<Option<Candidates<S>>, Error> {
        let Some(nodes) = self.nodes.snapshot()? else {
            return Ok(None);
        };
        let indices = match select(&route, nodes.iter().enumerate()) {
            Err(Error::RouteUnknown) => {
                metrics::counter!("ton_router_miss_count").increment(1);
                select(&Route::Latest, nodes.iter().enumerate())
            }
            Err(Error::RouteNotAvailable) => {
                metrics::counter!("ton_router_delayed_count").increment(1);
                Err(Error::RouteNotAvailable)
            }
            other => other,
        }?;
        Ok(Some(Candidates { nodes, indices }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route::BlockCriteria;
    use crate::route::registry::Registry;
    use crate::route::tests::header;
    use rstest::rstest;
    use std::rc::Rc;

    #[rstest]
    #[case::seqno(BlockCriteria::Seqno { shard: i64::MIN, seqno: 21 })]
    #[case::logical_time(BlockCriteria::LogicalTime { address: [0; 32], lt: 210 })]
    fn routing_tracks_blocks_becoming_available_and_then_pruned(#[case] criteria: BlockCriteria) {
        let archive = node(10, 20);
        let latest = node(30, 40);
        let router = Router::new([archive.clone(), latest.clone()]);
        let route = Route::Block {
            chain: -1,
            criteria,
        };
        archive.upsert_right_end(&header(22).id);

        let pending = router.route(route);
        archive.upsert_right(&header(22));
        let available = router.route(route).unwrap();
        archive.upsert_left(&header(22));
        let fallback = router.route(route).unwrap();

        assert!(matches!(pending, Err(Error::RouteNotAvailable)));
        assert!(matches!(&available[..], [node] if Rc::ptr_eq(node, &archive)));
        assert!(matches!(&fallback[..], [node] if Rc::ptr_eq(node, &latest)));
    }

    #[test]
    fn latest_tracks_nodes_catching_up_and_overtaking_each_other() {
        let first = node(10, 20);
        let second = node(10, 19);
        let router = Router::new([first.clone(), second.clone()]);

        let initial = router.route(Route::Latest).unwrap();
        second.upsert_right(&header(20));
        let tied = router.route(Route::Latest).unwrap();
        second.upsert_right(&header(21));
        let current = router.route(Route::Latest).unwrap();

        assert!(matches!(&initial[..], [node] if Rc::ptr_eq(node, &first)));
        assert_eq!(tied.len(), 2);
        assert!(matches!(&current[..], [node] if Rc::ptr_eq(node, &second)));
    }

    #[test]
    fn unknown_block_stays_unknown_until_a_latest_node_is_available() {
        let node = Rc::new(Registry::default());
        let router = Router::new([node.clone()]);
        let route = Route::Block {
            chain: -1,
            criteria: BlockCriteria::Seqno {
                shard: i64::MIN,
                seqno: 1,
            },
        };

        let unknown = router.route(route);
        node.upsert_left(&header(10));
        node.upsert_right(&header(20));
        let fallback = router.route(route).unwrap();

        assert!(matches!(unknown, Err(Error::RouteUnknown)));
        assert!(matches!(&fallback[..], [selected] if Rc::ptr_eq(selected, &node)));
    }

    impl Routed for Rc<Registry> {
        fn contains(&self, chain: &i32, criteria: &BlockCriteria) -> bool {
            self.as_ref().contains(chain, criteria, false)
        }

        fn contains_not_available(&self, chain: &i32, criteria: &BlockCriteria) -> bool {
            self.as_ref().contains(chain, criteria, true)
        }

        fn last_seqno(&self) -> Option<i32> {
            self.get_last_seqno(&(-1, i64::MIN))
        }
    }

    fn node(first: i32, last: i32) -> Rc<Registry> {
        let registry = Rc::new(Registry::default());
        registry.upsert_left(&header(first));
        registry.upsert_right(&header(last));
        registry
    }
}
