use anyhow::Result;
use atellar_api::v1;
use clap::Args;

use crate::print::{DATE_TIME, TIME, Table, enum_name, local};
use crate::{Env, until_stopped};

#[derive(Args)]
pub struct Flows {
    /// only this namespace
    #[arg(short, long)]
    namespace: String,
    /// only this container
    #[arg(long)]
    container: String,
    /// only this node
    #[arg(long)]
    node: String,
    /// most recent flows to list
    #[arg(long, default_value_t = 100)]
    limit: i32,
    /// follow new flows
    #[arg(short, long)]
    watch: bool,
}

impl Flows {
    pub async fn run(self, env: &mut Env<'_>) -> Result<()> {
        let Flows { namespace, container, node, limit, watch } = self;
        let req = v1::FlowsRequest { namespace, container, node, limit, ..Default::default() };
        let mut table = Table::new(&[
            "TIME",
            "NODE",
            "NAMESPACE",
            "CONTAINER",
            "PROTO",
            "SRC",
            "DST",
            "PACKETS",
            "BYTES",
            "VERDICT",
        ]);
        let hub = env.hub().await?;
        if !watch {
            for flow in hub.flows.list_flows(req).await?.into_owned().items {
                table.row(row(flow));
            }
            return Ok(table.flush(env.out)?);
        }
        until_stopped(async {
            let mut flows = hub.flows.watch_flows(req).await?;
            while let Some(flow) = flows.message().await? {
                table.row(row(flow.to_owned_message()));
                table.flush(env.out)?;
            }
            Ok(())
        })
        .await
    }
}

fn row(f: v1::Flow) -> Vec<String> {
    let mut verdict = enum_name(f.verdict);
    if !f.drop_reason.is_empty() {
        verdict += &format!(" ({})", f.drop_reason);
    }
    vec![
        local(&f.start_time, TIME),
        f.node,
        f.namespace,
        f.container,
        enum_name(f.protocol),
        format!("{}:{}", f.src, f.src_port),
        format!("{}:{}", f.dst, f.dst_port),
        f.packets.to_string(),
        f.bytes.to_string(),
        verdict,
    ]
}

#[derive(Args)]
pub struct Audit {
    /// entries to list
    #[arg(long, default_value_t = 100)]
    limit: i32,
    /// only writes by this subject
    #[arg(long)]
    subject: String,
}

impl Audit {
    pub async fn run(self, env: &mut Env<'_>) -> Result<()> {
        let req = v1::ListAuditRequest { limit: self.limit, subject: self.subject, ..Default::default() };
        let mut table = Table::new(&["TIME", "SUBJECT", "ACTION", "NAMESPACE", "NAME", "RESULT"]);
        for a in env.hub().await?.audit.list_audit(req).await?.into_owned().items {
            let subject = format!("{}/{}", a.subject.r#type, a.subject.name);
            table.row(vec![local(&a.time, DATE_TIME), subject, a.action, a.namespace, a.name, a.result]);
        }
        Ok(table.flush(env.out)?)
    }
}
