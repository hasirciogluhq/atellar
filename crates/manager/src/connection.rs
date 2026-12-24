use std::future::ready;

use atellar_api::v1;
use atellar_stream::Feed;
use connectrpc::{ConnectError, Response, ServiceResult, ServiceStream};
use futures::{FutureExt, StreamExt, stream};
use tokio::sync::{SetOnce, mpsc};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

/// How many messages besides the feed may wait for a slow peer.
const QUEUE: usize = 64;

/// The open stream of an agent or workload, which gets messages `T`.
pub struct Connection<T> {
    pub feed: Feed,
    /// Set once the feed holds everything the peer needs; until then nothing
    /// of it is sent.
    pub filled: SetOnce<()>,
    /// Messages that are not part of the feed.
    pub out: mpsc::Sender<T>,
    pub cancel: CancellationToken,
}

impl<T: Send + 'static> Connection<T> {
    pub fn new(cancel: CancellationToken) -> (Self, mpsc::Receiver<T>) {
        let (out, queued) = mpsc::channel(QUEUE);
        (Self { feed: Feed::default(), filled: SetOnce::new(), out, cancel }, queued)
    }

    /// Answers the peer with the feed and what is queued, until `read`, which
    /// handles the messages of the peer in its own task, ends or the connection
    /// is cancelled. `owner` is what holds the connection.
    pub fn serve<O: AsRef<Self> + Send + Sync + 'static>(
        owner: std::sync::Arc<O>,
        queued: mpsc::Receiver<T>,
        update: fn(v1::Changes) -> T,
        read: impl Future<Output = Result<(), ConnectError>> + Send + 'static,
    ) -> ServiceResult<ServiceStream<T>> {
        let cancel = (*owner).as_ref().cancel.clone();
        let read = async move { cancel.run_until_cancelled(read).await.unwrap_or(Ok(())) };
        let read = AbortOnDropHandle::new(tokio::spawn(read));
        let end = read.map(|end| end.unwrap_or(Ok(())).map(|()| None)).into_stream();
        let changes = async move {
            (*owner).as_ref().filled.wait().await;
            (*owner).as_ref().feed.serve()
        };
        let queued = stream::unfold(queued, |mut queued| async { Some((queued.recv().await?, queued)) });
        let updates = stream::select(queued, changes.flatten_stream().map(update)).map(|u| Ok(Some(u)));
        Response::stream_ok(stream::select(end, updates).scan((), |(), item| ready(Result::transpose(item))))
    }
}
