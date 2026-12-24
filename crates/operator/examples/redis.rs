//! Keeps a Redis for every object of the kind `redis`:
//!
//! ```text
//! atellar kinds create redis --field version=string:8 --field replicas=int:1
//! ```

use atellar_operator::{Context, Labels, Object, Result, Status, ready, v1, waiting};
use serde::Deserialize;

#[derive(Deserialize)]
pub struct Redis {
    version: String,
    replicas: i32,
}

pub async fn reconcile(ctx: Context, redis: Object<Redis>) -> Result<Status> {
    let Redis { version, replicas } = redis.spec;
    let labels: Labels = [("redis".into(), redis.meta.name)].into_iter().collect();
    let spec = v1::ContainerSpec { image: format!("redis:{version}"), ..Default::default() };
    let template = v1::Template { labels: labels.clone(), spec: spec.into(), ..Default::default() };
    let redis = v1::Deployment { replicas, template: template.into(), ..Default::default() };
    let status = ctx.apply(redis).await?.status;
    let ports = vec![v1::ServicePort { port: 6379, ..Default::default() }];
    ctx.apply(v1::Service { selector: labels, ports, ..Default::default() }).await?;
    if status.ready_replicas < replicas {
        return Ok(waiting(format!("{} of {replicas} replicas are ready", status.ready_replicas)));
    }
    Ok(ready())
}

#[tokio::main]
async fn main() -> Result<()> {
    atellar_operator::run("redis", reconcile).await
}
