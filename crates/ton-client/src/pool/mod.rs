use std::time::Duration;

mod balance;
mod discover;
mod forward;

pub use balance::Balance;
pub(crate) use discover::{DiscoveredNodes, Nodes};
pub use discover::{LiteServerDiscoverError, LiteServerDiscoverHandle};
pub use forward::Forward;

pub(crate) const DEFAULT_ROUTE_TIMEOUT: Duration = Duration::from_millis(1500);
