use anyhow::Result;
use atellar_api::v1;
use clap::Subcommand;

use crate::Env;
use crate::kinds::{self, Namespace, kind};
use crate::print::{age, enum_name, yes_no};
use crate::spec::parse_enum;

kind!(Ingress: namespaced "ingresses", Verb, ingresses {
    list_ingresses, watch_ingresses, get get_ingress, delete delete_ingress
}, |i| {
    "NAMESPACE": i.meta.namespace,
    "NAME": i.meta.name,
    "PROTOCOL": enum_name(i.protocol),
    "HOST": i.host,
    "PATH": i.path,
    "PORT": i.port,
    "SERVICE": format!("{}:{}", i.service, i.service_port),
    "CERT": yes_no(i.status.certificate_ready),
    "AGE": age(&i.meta),
});

#[derive(Subcommand)]
pub enum Verb {
    /// Publish a Service through the ingress nodes
    #[command(long_about = "Publish a Service through the ingress nodes: HTTPS by host and path
(certificates from Let's Encrypt), or a public TCP port with --protocol tcp.")]
    Create {
        name: String,
        #[command(flatten)]
        ns: Namespace,
        /// http or tcp
        #[arg(long, default_value = "http", value_parser = parse_enum::<v1::IngressProtocol>)]
        protocol: v1::IngressProtocol,
        /// http: host name
        #[arg(long)]
        host: String,
        /// http: path prefix
        #[arg(long, default_value = "/")]
        path: String,
        /// tcp: public port on the ingress nodes
        #[arg(long, default_value_t = 0)]
        port: i32,
        /// backend Service
        #[arg(long)]
        service: String,
        /// backend Service port
        #[arg(long, default_value_t = 0)]
        service_port: i32,
        /// tcp: send a PROXY protocol v2 header
        #[arg(long)]
        proxy_protocol: bool,
        /// idle timeout in seconds (0 = default)
        #[arg(long, default_value_t = 0)]
        timeout: i32,
    },
}

impl kinds::Verb for Verb {
    async fn run(self, env: &mut Env<'_>) -> Result<()> {
        let Verb::Create { name, ns, protocol, host, path, port, service, service_port, proxy_protocol, timeout } =
            self;
        let ingress = v1::Ingress {
            meta: ns.meta(name).into(),
            protocol: protocol.into(),
            host,
            path,
            port,
            service,
            service_port,
            proxy_protocol,
            timeout_seconds: timeout,
            ..Default::default()
        };
        let req = v1::CreateIngressRequest { ingress: ingress.into(), ..Default::default() };
        let created = env.hub().await?.ingresses.create_ingress(req).await?;
        env.print(&[created.into_owned()])
    }
}
