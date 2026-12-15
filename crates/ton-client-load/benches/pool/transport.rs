//! Deterministic one-block chain for the real discovery and routing stack.
use std::future::{Ready, ready};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;
use ton_tower::{Request, request::*, response::*};
use tower::Service;

#[derive(Clone)]
pub struct Local {
    pub primary: bool,
    pub delay: Arc<AtomicU64>,
}

impl Service<Sync> for Local {
    type Response = BlockIdExt;
    type Error = anyhow::Error;
    type Future = std::pin::Pin<Box<dyn Future<Output = anyhow::Result<BlockIdExt>> + Send>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<anyhow::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _: Sync) -> Self::Future {
        let delay = self.delay.load(Ordering::Relaxed);
        let millis = if self.primary { delay.min(1) } else { delay };
        Box::pin(async move {
            if millis != 0 {
                tokio::time::sleep(Duration::from_millis(millis)).await;
            }
            Ok(block())
        })
    }
}

macro_rules! reply {
    ($request:ty, $response:expr) => {
        impl Service<$request> for Local {
            type Response = <$request as Request>::Response;
            type Error = anyhow::Error;
            type Future = Ready<anyhow::Result<Self::Response>>;

            fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<anyhow::Result<()>> {
                Poll::Ready(Ok(()))
            }

            fn call(&mut self, _: $request) -> Self::Future {
                ready($response)
            }
        }
    };
}

reply!(
    GetMasterchainInfo,
    Ok(MasterchainInfo {
        last: block(),
        init: block(),
        state_root_hash: String::new(),
    })
);
reply!(LookUpBlockBySeqno, Ok(block()));
reply!(GetBlockHeader, Ok(header()));
reply!(GetShards, Ok(Vec::new()));

macro_rules! unsupported {
    ($($request:ty),*) => {
        $(reply!($request, Err(anyhow::anyhow!("unexpected request: {}", stringify!($request))));)*
    };
}

unsupported!(
    LookUpBlockByLt,
    GetTransactionIds,
    GetTransactions,
    GetAccountState,
    GetAccountStateOnBlock,
    GetAccountStateByTransaction,
    GetAccountTransactions,
    GetShardAccountCell,
    GetShardAccountCellOnBlock,
    GetShardAccountCellByTransaction,
    RunGetMethod,
    SendMessage,
    SendMessageReturningHash
);

fn block() -> BlockIdExt {
    BlockIdExt {
        workchain: -1,
        shard: i64::MIN,
        seqno: 1,
        root_hash: String::new(),
        file_hash: String::new(),
    }
}

fn header() -> BlockHeader {
    BlockHeader {
        id: block(),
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
        is_key_block: true,
        prev_key_block_seqno: 0,
        start_lt: 0,
        end_lt: 1,
        gen_utime: 0,
        vert_seqno: 0,
        prev_blocks: Vec::new(),
    }
}
