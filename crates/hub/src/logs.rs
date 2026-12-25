//! Container logs: a request travels from the Hub over the Manager to the
//! node's agent on the sync streams, and the lines come back the same way.

use std::time::Duration;

use atellar_api::v1;
use atellar_auth::Verb;
use atellar_store::new_id;
use connectrpc::{ConnectError, RequestContext, ServiceResult, ServiceStream};
use futures::{Stream, StreamExt, TryStreamExt};
use tokio::sync::mpsc::{self, Receiver};
use tokio::time::timeout;

use crate::Hub;
use crate::managers::update;
use crate::peers::{forward, is_forwarded};

/// How many answers may wait for a slow reader.
const QUEUE: usize = 64;
/// How long a node may stay silent, unless the log is followed.
const TIMEOUT: Duration = Duration::from_secs(30);

/// An open request. Dropping it stops the node from sending more.
struct Request {
    hub: Hub,
    cluster: String,
    id: String,
    follow: bool,
    answers: Receiver<v1::LogData>,
}

impl Drop for Request {
    fn drop(&mut self) {
        self.hub.logs.lock().unwrap().remove(&self.id);
        let cancel = v1::LogRequest { id: self.id.clone(), cancel: true, ..Default::default() };
        self.hub.send_to_manager(&self.cluster, update(cancel));
    }
}

impl Request {
    async fn next(&mut self) -> Result<v1::LogData, ConnectError> {
        let answer = if self.follow {
            self.answers.recv().await
        } else {
            let answer = timeout(TIMEOUT, self.answers.recv()).await;
            answer.map_err(|_| ConnectError::deadline_exceeded("node did not answer"))?
        };
        answer.ok_or_else(|| ConnectError::unavailable("client too slow; watch again"))
    }
}

impl Hub {
    pub(crate) async fn container_logs(
        &self,
        ctx: &RequestContext,
        req: v1::LogsRequest,
    ) -> ServiceResult<ServiceStream<v1::LogLine>> {
        let revoked = self.revoked(ctx).await?;
        self.authorize(ctx, "containers", Verb::Read, &req.namespace).await?;
        let container = self.table::<v1::Container>().get(&req.namespace, &req.name).await?;
        let cluster = container.status.cluster.clone();
        if !self.holds(&cluster)
            && !is_forwarded(ctx)
            && let Some(addr) = self.holder(&cluster).await
        {
            let (transport, config) = self.connect(&addr)?;
            let lines = v1::ContainerServiceClient::new(transport, config).logs_with_options(req, forward(ctx)).await?;
            let lines = futures::stream::try_unfold(lines, |mut lines| async {
                let Some(line) = lines.message().await? else { return Ok(None) };
                Ok(Some((line.to_owned_message(), lines)))
            });
            return self.stream(lines.take_until(revoked));
        }

        let (tx, answers) = mpsc::channel(QUEUE);
        let id = new_id("log");
        self.logs.lock().unwrap().insert(id.clone(), tx);
        let request = Request { hub: self.clone(), cluster, id: id.clone(), follow: req.follow, answers };
        let v1::LogsRequest { namespace, name, follow, tail, .. } = req;
        let start = v1::LogRequest { id, namespace, name, follow, tail, ..Default::default() };
        if !self.send_to_manager(&request.cluster, update(start)) {
            return Err(ConnectError::unavailable("the container's cluster is not connected"));
        }
        self.stream(lines(request).take_until(revoked))
    }

    /// Passes on an answer to the request it belongs to. A reader that is too
    /// slow is ended rather than left with a gap.
    pub(crate) fn log_received(&self, data: v1::LogData) {
        let mut logs = self.logs.lock().unwrap();
        let id = data.id.clone();
        if logs.get(&id).is_some_and(|answers| answers.try_send(data).is_err()) {
            logs.remove(&id);
        }
    }
}

fn lines(request: Request) -> impl Stream<Item = Result<v1::LogLine, ConnectError>> {
    let answers = futures::stream::try_unfold(Some(request), |request| async {
        let Some(mut request) = request else { return Ok(None) };
        let answer = request.next().await?;
        let last = answer.done || !answer.error.is_empty();
        Ok::<_, ConnectError>(Some((answer, (!last).then_some(request))))
    });
    answers
        .map_ok(|answer| {
            let error = (!answer.error.is_empty()).then(|| Err(ConnectError::unavailable(answer.error)));
            futures::stream::iter(answer.lines.into_iter().map(Ok).chain(error))
        })
        .try_flatten()
}
