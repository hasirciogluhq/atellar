//! rtnetlink requests in one network namespace, for this crate and the
//! backbone.

use std::net::{IpAddr, Ipv4Addr};

use anyhow::{Context, Result, bail};
use futures::StreamExt;
use ipnet::IpNet;
use nix::libc;
use rtnetlink::{
    Handle, LinkUnspec, RouteMessageBuilder,
    packet_core::{NLM_F_DUMP, NLM_F_DUMP_INTR, NLM_F_REQUEST, NetlinkMessage, NetlinkPayload},
    packet_route::{
        AddressFamily, RouteNetlinkMessage,
        address::{AddressAttribute, AddressFlags, AddressMessage},
        link::{InfoData, InfoKind, InfoVrf, LinkAttribute, LinkFlags, LinkInfo, LinkMessage},
        route::{RouteAttribute, RouteMessage},
        rule::{RuleAttribute, RuleMessage},
    },
};

/// How often a listing starts over when the kernel's state changes meanwhile.
const DUMP_ATTEMPTS: usize = 10;

/// The attributes of a link this crate looks at.
#[derive(Clone, Debug)]
pub struct Link {
    pub index: u32,
    pub name: String,
    pub kind: Option<InfoKind>,
    pub vrf_table: Option<u32>,
    /// Index of the other end of a veth.
    pub peer: Option<u32>,
    pub mtu: u32,
    pub mac: Vec<u8>,
    pub controller: Option<u32>,
    pub up: bool,
}

impl From<LinkMessage> for Link {
    fn from(m: LinkMessage) -> Self {
        let mut l = Self {
            index: m.header.index,
            name: String::new(),
            kind: None,
            vrf_table: None,
            peer: None,
            mtu: 0,
            mac: Vec::new(),
            controller: None,
            up: m.header.flags.contains(LinkFlags::Up),
        };
        for a in m.attributes {
            match a {
                LinkAttribute::IfName(name) => l.name = name,
                LinkAttribute::Mtu(mtu) => l.mtu = mtu,
                LinkAttribute::Address(mac) => l.mac = mac,
                LinkAttribute::Controller(index) => l.controller = Some(index),
                LinkAttribute::Link(index) => l.peer = Some(index),
                LinkAttribute::LinkInfo(infos) => {
                    for info in infos {
                        match info {
                            LinkInfo::Kind(kind) => l.kind = Some(kind),
                            LinkInfo::Data(InfoData::Vrf(data)) => {
                                l.vrf_table = data.iter().find_map(|d| match d {
                                    InfoVrf::TableId(table) => Some(*table),
                                    _ => None,
                                });
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        l
    }
}

/// A netlink socket. Requests complete while its connection is polled.
#[derive(Clone)]
pub struct Rtnl(Handle);

impl Rtnl {
    /// Opens a socket in the network namespace of the calling thread.
    pub fn connect() -> Result<(impl Future<Output = ()> + Send + 'static, Self)> {
        let (connection, handle, _) = rtnetlink::new_connection().context("rtnetlink")?;
        Ok((connection, Self(handle)))
    }

    /// Lists objects. A listing the kernel marks as interrupted may lack some,
    /// so it starts over.
    async fn dump(&self, request: RouteNetlinkMessage) -> Result<Vec<RouteNetlinkMessage>> {
        for _ in 0..DUMP_ATTEMPTS {
            let mut message = NetlinkMessage::from(request.clone());
            message.header.flags = NLM_F_REQUEST | NLM_F_DUMP;
            let replies: Vec<_> = self.0.clone().request(message)?.collect().await;
            if replies.iter().any(|m| m.header.flags & NLM_F_DUMP_INTR != 0) {
                continue;
            }
            let mut out = Vec::with_capacity(replies.len());
            for m in replies {
                match m.payload {
                    NetlinkPayload::InnerMessage(m) => out.push(m),
                    NetlinkPayload::Error(e) => return Err(e.to_io().into()),
                    _ => {}
                }
            }
            return Ok(out);
        }
        bail!("netlink listing interrupted {DUMP_ATTEMPTS} times")
    }

    pub async fn links(&self) -> Result<Vec<Link>> {
        let links = self.dump(RouteNetlinkMessage::GetLink(LinkMessage::default())).await.context("list links")?;
        Ok(links
            .into_iter()
            .filter_map(|m| if let RouteNetlinkMessage::NewLink(l) = m { Some(l.into()) } else { None })
            .collect())
    }

    pub async fn link(&self, name: &str) -> Result<Option<Link>> {
        match Box::pin(self.0.link().get().match_name(name).execute()).next().await {
            Some(Ok(l)) => Ok(Some(l.into())),
            Some(Err(e)) if errno(&e) == libc::ENODEV => Ok(None),
            Some(Err(e)) => Err(e).with_context(|| format!("link {name}")),
            None => bail!("link {name}: no answer"),
        }
    }

    /// Creates a link with `message` unless one with its name exists.
    pub async fn ensure_link(&self, name: &str, kind: InfoKind, message: LinkMessage) -> Result<Link> {
        let mut link = self.link(name).await?;
        if link.is_none() {
            self.0.link().add(message).execute().await.with_context(|| format!("add link {name}"))?;
            link = self.link(name).await?;
        }
        let link = link.with_context(|| format!("link {name} disappeared"))?;
        if link.kind.as_ref() != Some(&kind) {
            bail!("link {name} is a {:?}, not a {kind:?}", link.kind);
        }
        Ok(link)
    }

    /// Sets the given attributes that differ on a link and brings it up.
    pub async fn adjust_link(
        &self,
        link: &Link,
        mtu: Option<u32>,
        mac: Option<[u8; 6]>,
        controller: Option<u32>,
    ) -> Result<()> {
        let mut message = LinkUnspec::new_with_index(link.index);
        let mut differs = !link.up;
        if let Some(mtu) = mtu.filter(|&m| m != link.mtu) {
            message = message.mtu(mtu);
            differs = true;
        }
        if let Some(mac) = mac.filter(|m| m[..] != link.mac) {
            message = message.address(mac.into());
            differs = true;
        }
        if let Some(controller) = controller.filter(|&c| Some(c) != link.controller) {
            message = message.controller(controller);
            differs = true;
        }
        if differs {
            let message = message.up().build();
            self.0.link().set(message).execute().await.with_context(|| format!("set link {}", link.name))?;
        }
        Ok(())
    }

    /// Deletes a link; deleting a missing one is fine.
    pub async fn delete_link(&self, name: &str) -> Result<()> {
        let Some(link) = self.link(name).await? else { return Ok(()) };
        tolerate(self.0.link().del(link.index).execute().await, libc::ENODEV)
            .with_context(|| format!("delete link {name}"))
    }

    /// Adds an address of a single host unless the link has it, without
    /// duplicate address detection.
    pub async fn add_address(&self, link: u32, addr: IpAddr) -> Result<()> {
        let mut request = self.0.address().add(link, addr, IpNet::from(addr).prefix_len());
        request.message_mut().attributes.push(AddressAttribute::Flags(AddressFlags::Nodad));
        tolerate(request.execute().await, libc::EEXIST)
    }

    /// The IPv4 addresses of a link.
    pub async fn ipv4_addresses(&self, link: u32) -> Result<Vec<Ipv4Addr>> {
        let mut request = AddressMessage::default();
        request.header.family = AddressFamily::Inet;
        let addresses = self.dump(RouteNetlinkMessage::GetAddress(request)).await.context("list addresses")?;
        Ok(addresses
            .into_iter()
            .filter_map(|m| if let RouteNetlinkMessage::NewAddress(a) = m { Some(a) } else { None })
            .filter(|a| a.header.index == link)
            .flat_map(|a| a.attributes)
            .filter_map(|a| if let AddressAttribute::Local(IpAddr::V4(ip)) = a { Some(ip) } else { None })
            .collect())
    }

    /// Deletes an address of a single host; deleting a missing one is fine.
    pub async fn delete_address(&self, link: u32, addr: IpAddr) -> Result<()> {
        let mut message = AddressMessage::default();
        message.header.family = if addr.is_ipv4() { AddressFamily::Inet } else { AddressFamily::Inet6 };
        message.header.prefix_len = IpNet::from(addr).prefix_len();
        message.header.index = link;
        message.attributes.push(AddressAttribute::Local(addr));
        tolerate(self.0.address().del(message).execute().await, libc::EADDRNOTAVAIL)
    }

    /// Sets a permanent neighbor entry.
    pub async fn set_neighbour(&self, link: u32, addr: IpAddr, mac: [u8; 6]) -> Result<()> {
        let request = self.0.neighbours().add(link, addr).link_layer_address(&mac).replace();
        request.execute().await.with_context(|| format!("neighbor {addr}"))
    }

    /// The routes of a table, of both families with `AddressFamily::Unspec`.
    pub async fn routes(&self, family: AddressFamily, table: u32) -> Result<Vec<RouteMessage>> {
        let mut request = RouteMessage::default();
        request.header.address_family = family;
        let routes = self.dump(RouteNetlinkMessage::GetRoute(request)).await.context("list routes")?;
        let routes =
            routes.into_iter().filter_map(|m| if let RouteNetlinkMessage::NewRoute(r) = m { Some(r) } else { None });
        Ok(routes.filter(|r| route_table(r) == table).collect())
    }

    /// The route the host uses to reach an address.
    pub async fn route_to(&self, addr: Ipv4Addr) -> Result<RouteMessage> {
        let request = RouteMessageBuilder::<Ipv4Addr>::new().destination_prefix(addr, 32).build();
        let route = Box::pin(self.0.route().get(request).execute()).next().await;
        route.context("no answer")?.with_context(|| format!("route to {addr}"))
    }

    pub async fn set_route(&self, route: RouteMessage) -> Result<()> {
        Ok(self.0.route().add(route).replace().execute().await?)
    }

    /// Deletes a route; deleting a missing one is fine.
    pub async fn delete_route(&self, route: RouteMessage) -> Result<()> {
        tolerate(self.0.route().del(route).execute().await, libc::ESRCH).context("delete route")
    }

    pub async fn rules(&self, family: AddressFamily) -> Result<Vec<RuleMessage>> {
        let mut request = RuleMessage::default();
        request.header.family = family;
        let rules = self.dump(RouteNetlinkMessage::GetRule(request)).await.context("list rules")?;
        Ok(rules
            .into_iter()
            .filter_map(|m| if let RouteNetlinkMessage::NewRule(r) = m { Some(r) } else { None })
            .collect())
    }

    /// Adds a rule unless it exists.
    pub async fn add_rule(&self, rule: RuleMessage) -> Result<()> {
        let mut request = self.0.rule().add();
        *request.message_mut() = rule;
        tolerate(request.execute().await, libc::EEXIST).context("add rule")
    }

    /// Deletes a rule; deleting a missing one is fine.
    pub async fn delete_rule(&self, rule: RuleMessage) -> Result<()> {
        tolerate(self.0.rule().del(rule).execute().await, libc::ENOENT).context("delete rule")
    }
}

/// Tables above 255 are only in the attribute.
fn route_table(r: &RouteMessage) -> u32 {
    let table = r.attributes.iter().find_map(|a| if let RouteAttribute::Table(t) = a { Some(*t) } else { None });
    table.unwrap_or(r.header.table.into())
}

pub fn rule_table(r: &RuleMessage) -> u32 {
    let table = r.attributes.iter().find_map(|a| if let RuleAttribute::Table(t) = a { Some(*t) } else { None });
    table.unwrap_or(r.header.table.into())
}

fn errno(e: &rtnetlink::Error) -> i32 {
    if let rtnetlink::Error::NetlinkError(e) = e { -e.raw_code() } else { 0 }
}

/// Takes the error saying that there was nothing to do as success.
fn tolerate(result: Result<(), rtnetlink::Error>, expected: i32) -> Result<()> {
    match result {
        Err(e) if errno(&e) != expected => Err(e.into()),
        _ => Ok(()),
    }
}
