use anyhow::Result;
use atellar_api::v1;
use clap::Subcommand;

use crate::Env;
use crate::kinds::{self, Namespace, kind};
use crate::print::age;
use crate::spec::{self, Labels, parse};

kind!(AccessGrant: namespaced "access-grants", Verb, access_grants {
    list_access_grants, watch_access_grants, get get_access_grant,
    delete delete_access_grant
}, |g| {
    "NAMESPACE": g.meta.namespace,
    "NAME": g.meta.name,
    "FROM": g.from_namespace,
    "SELECTOR": spec::selector(&g.from_selector),
    "SERVICES": g.services.iter().map(service).collect::<Vec<_>>().join(","),
    "AGE": age(&g.meta),
});

fn service(granted: &v1::GrantedService) -> String {
    match granted.port {
        0 => granted.service.clone(),
        port => format!("{}:{port}", granted.service),
    }
}

#[derive(Subcommand)]
pub enum Verb {
    /// Let a Default namespace reach Services of a Private namespace
    #[command(long_about = "Let containers of a Default namespace reach Services of the Private namespace
-n, directly and in this direction only. They find a Service at
SERVICE.NAMESPACE.atellar.internal; for everyone else the name does not exist.
Deleting the grant cuts open connections. Needs access_grants:write in the
Private namespace.")]
    Create {
        name: String,
        #[command(flatten)]
        ns: Namespace,
        /// Default namespace that gets access
        #[arg(long)]
        from: String,
        /// its containers that get access, k=v (empty: all)
        #[arg(long, value_parser = spec::labels)]
        from_selector: Vec<Labels>,
        /// Service of the Private namespace, NAME[:PORT] (repeatable)
        #[arg(long, required = true, value_parser = parse_service)]
        service: Vec<v1::GrantedService>,
    },
}

impl kinds::Verb for Verb {
    async fn run(self, env: &mut Env<'_>) -> Result<()> {
        let Verb::Create { name, ns, from, from_selector, service } = self;
        let grant = v1::AccessGrant {
            meta: ns.meta(name).into(),
            from_namespace: from,
            from_selector: spec::merge(from_selector),
            services: service,
            ..Default::default()
        };
        let req = v1::CreateAccessGrantRequest { access_grant: grant.into(), ..Default::default() };
        let created = env.hub().await?.access_grants.create_access_grant(req).await?;
        env.print(&[created.into_owned()])
    }
}

/// Reads NAME[:PORT].
fn parse_service(s: &str) -> Result<v1::GrantedService> {
    let (service, port) = match s.split_once(':') {
        Some((service, port)) => (service, parse(port)?),
        None => (s, 0),
    };
    Ok(v1::GrantedService { service: service.into(), port, ..Default::default() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn services() {
        for (input, want) in
            [("web", Some(("web", 0))), ("db:5432", Some(("db", 5432))), ("db:x", None), ("db:", None), ("a:1:2", None)]
        {
            let got = parse_service(input).ok();
            assert_eq!(got.as_ref().map(|g| (g.service.as_str(), g.port)), want, "{input}");
            assert!(got.is_none_or(|g| service(&g) == input), "{input}");
        }
    }
}
