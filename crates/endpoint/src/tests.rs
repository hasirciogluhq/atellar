use std::{collections::HashMap, process::Command};

use super::{
    testing::{Node, ask, ask_vrf, dial_tcp, echo, serve_tcp},
    *,
};

/// Runs `ip` with the words of `args` in the namespace of the test thread.
fn ip(args: &str) -> String {
    let out = Command::new("ip").args(args.split_whitespace()).output().unwrap();
    assert!(out.status.success(), "ip {args}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

async fn link(node: &Node, name: &str) -> Link {
    node.endpoints.host.link(name).await.unwrap().unwrap_or_else(|| panic!("no link {name}"))
}

/// The routes of a table as "[unreachable] destination [via gateway]".
async fn table_routes(node: &Node, table: u32) -> Vec<String> {
    let routes = node.endpoints.host.routes(AddressFamily::Unspec, table).await.unwrap();
    routes
        .iter()
        .map(|r| {
            let mut s = destination(r).unwrap().to_string();
            if r.header.kind == RouteType::Unreachable {
                s = format!("unreachable {s}");
            }
            for a in &r.attributes {
                match a {
                    RouteAttribute::Gateway(RouteAddress::Inet(gw)) => s += &format!(" via {gw}"),
                    RouteAttribute::Gateway(RouteAddress::Inet6(gw)) => s += &format!(" via {gw}"),
                    _ => {}
                }
            }
            s
        })
        .collect()
}

/// Whether a rule for `table` with `priority` and `extra` exists.
async fn has_rule(node: &Node, family: AddressFamily, table: u32, priority: u32, extra: &[RuleAttribute]) -> bool {
    node.endpoints.host.rules(family).await.unwrap().iter().any(|r| {
        // The kernel leaves out priority 0.
        let found = r.attributes.iter().find_map(|a| if let RuleAttribute::Priority(p) = a { Some(*p) } else { None });
        rtnl::rule_table(r) == table && found.unwrap_or(0) == priority && extra.iter().all(|a| r.attributes.contains(a))
    })
}

#[test]
fn derives_macs() {
    for (addr, want) in [
        (Ipv4Addr::new(10, 12, 44, 3), [0x02, 0xa7, 0x0a, 0x0c, 0x2c, 0x03]),
        (Ipv4Addr::new(0, 0, 0, 1), [0x02, 0xa7, 0, 0, 0, 1]),
        (Ipv4Addr::BROADCAST, [0x02, 0xa7, 0xff, 0xff, 0xff, 0xff]),
    ] {
        assert_eq!(mac(addr), want, "{addr}");
    }
}

#[tokio::test]
#[ignore = "needs root"]
async fn domain() {
    let node = Node::new().await;
    let e = &node.endpoints;
    ip("link add up0 type dummy");
    ip("link set up0 up");
    ip("addr add 192.0.2.1/24 dev up0");
    ip("addr add fd99::1/64 dev up0 nodad");
    ip("route add default via 192.0.2.254");
    ip("-6 route add default via fd99::fe");

    assert!(
        e.ensure_domain(Domain { id: 7, zone: 0, egress: true, public: false }).await.is_err(),
        "zone 0 is reserved"
    );
    let mut d = Domain { id: 7, zone: 3, egress: true, public: false };
    let links = e.ensure_domain(d).await.unwrap();
    assert_eq!(e.ensure_domain(d).await.unwrap(), links, "second ensure_domain");
    let (vrf, tx) = (link(&node, "atl-vrf7").await, link(&node, "atl-tx7").await);
    assert_eq!((vrf.vrf_table, vrf.up, vrf.index, tx.index), (Some(1003), true, links.vrf, links.tx));
    assert_eq!((tx.controller, tx.mtu, &tx.mac[..], tx.up), (Some(vrf.index), MTU, &HOST_MAC[..], true));
    let addrs = ip("addr show dev atl-vrf7");
    for want in ["inet 169.254.1.53/32 ", "inet6 fd00:a7e1::53/128 "] {
        assert!(addrs.contains(want), "addresses of atl-vrf7 lack {want}: {addrs}");
    }
    let egress = ["0.0.0.0/0 via 192.0.2.254", "::/0 via fd99::fe"].map(String::from);
    let unreachable = ["unreachable 0.0.0.0/0", "unreachable ::/0"].map(String::from);
    let routes = table_routes(&node, 1003).await;
    for want in egress.iter().chain(&unreachable) {
        assert!(routes.contains(want), "table 1003 lacks {want}: {routes:?}");
    }
    for family in FAMILIES {
        let mark = [RuleAttribute::FwMark(3), RuleAttribute::FwMask(0xffff)];
        assert!(has_rule(&node, family, 1003, 999, &mark).await, "{family:?} mark rule");
        assert!(has_rule(&node, family, TABLE_LOCAL, 1002, &[]).await, "{family:?} local rule at 1002");
        assert!(!has_rule(&node, family, TABLE_LOCAL, 0, &[]).await, "{family:?} local rule at 0");
    }

    // The copies follow the host's default routes.
    ip("route replace default via 192.0.2.253");
    ip("route add default metric 50 nexthop via 192.0.2.251 dev up0 nexthop via 192.0.2.252 dev up0");
    e.ensure_domain(d).await.unwrap();
    let copies = ip("route show table 1003 default");
    for want in ["via 192.0.2.253 dev up0", "nexthop via 192.0.2.251 dev up0", "nexthop via 192.0.2.252 dev up0"] {
        assert!(copies.contains(want), "table 1003 lacks {want}: {copies}");
    }
    ip("route del default metric 50");
    e.ensure_domain(d).await.unwrap();
    assert!(!ip("route show table 1003 default").contains("nexthop"), "copy of a removed default route left");

    // Egress off keeps only the unreachable defaults.
    d.egress = false;
    e.ensure_domain(d).await.unwrap();
    let routes = table_routes(&node, 1003).await;
    let mut defaults: Vec<_> = routes.iter().filter(|r| r.contains("/0")).collect();
    defaults.sort();
    assert_eq!(defaults, unreachable.iter().collect::<Vec<_>>(), "default routes after disabling egress");

    // Public ports without egress: the default route is there for the reverse
    // path filter, but not for packets of containers.
    for public in [true, false] {
        d.public = public;
        e.ensure_domain(d).await.unwrap();
        assert_eq!(table_routes(&node, 1003).await.contains(&"0.0.0.0/0 via 192.0.2.253".to_owned()), public);
        for priority in [997, 998] {
            assert_eq!(has_rule(&node, AddressFamily::Inet, 1003, priority, &[]).await, public, "rule {priority}");
        }
        let get = Command::new("ip").args(["route", "get", "198.51.100.1", "mark", "3"]).output().unwrap();
        assert!(!get.status.success(), "a container gets out with public {public}");
    }

    // Remote prefixes are declarative.
    let nets = |l: &[&str]| l.iter().map(|p| p.parse().unwrap()).collect::<Vec<IpNet>>();
    e.set_remote(7, &nets(&["10.9.0.0/16", "fd09::/48"])).await.unwrap();
    e.set_remote(7, &nets(&["10.9.0.0/16"])).await.unwrap();
    let routes = table_routes(&node, 1003).await;
    assert!(routes.contains(&"10.9.0.0/16".into()) && !routes.contains(&"fd09::/48".into()), "{routes:?}");

    // A new zone moves the domain to a new table and drops the old one.
    d.zone = 4;
    e.ensure_domain(d).await.unwrap();
    assert_eq!(link(&node, "atl-vrf7").await.vrf_table, Some(1004));
    assert_eq!(table_routes(&node, 1003).await, Vec::<String>::new());
    assert_eq!(e.list().await.unwrap(), Inventory { zones: BTreeMap::from([(7, Some(4))]), veths: vec![] });

    // A domain whose VRF is gone is still listed.
    ip("link del atl-vrf7");
    assert_eq!(e.list().await.unwrap().zones, BTreeMap::from([(7, None)]));
    e.ensure_domain(d).await.unwrap();

    e.remove_domain(7).await.unwrap();
    e.remove_domain(7).await.unwrap();
    assert!(e.host.link("atl-tx7").await.unwrap().is_none(), "atl-tx7 left");
    assert_eq!(table_routes(&node, 1004).await, Vec::<String>::new());
    for family in FAMILIES {
        assert!(!has_rule(&node, family, 1004, 999, &[]).await, "{family:?} rule left");
    }
}

/// Interfaces of an earlier agent keep their index and differing attributes
/// are repaired.
#[tokio::test]
#[ignore = "needs root"]
async fn adopts_and_repairs() {
    let mut node = Node::new().await;
    ip("link add atl-vrf100 type vrf table 1005");
    ip("link add atl-tx100 mtu 1400 type dummy");
    let d = Domain { id: 100, zone: 5, egress: false, public: false };
    let links = Links { vrf: link(&node, "atl-vrf100").await.index, tx: link(&node, "atl-tx100").await.index };
    assert_eq!(node.endpoints.ensure_domain(d).await.unwrap(), links);
    let tx = link(&node, "atl-tx100").await;
    assert_eq!((tx.mtu, &tx.mac[..], tx.controller), (MTU, &HOST_MAC[..], Some(links.vrf)));

    let (netns, index) = node.container("atlp1", 100, "10.0.0.2", "fd10::2").await;
    ip("link set atlp1 mtu 1400 nomaster down");
    let mut c = Container {
        host_name: "atlp1".into(),
        netns,
        domain: 100,
        ipv4: Ipv4Addr::new(10, 0, 0, 2),
        ipv6: "fd10::2".parse().unwrap(),
        own_stack: true,
    };
    assert_eq!(node.endpoints.add_container(&c).await.unwrap(), index);
    let host = link(&node, "atlp1").await;
    assert_eq!((host.mtu, host.controller, host.up), (MTU, Some(links.vrf), true));

    // Addresses that its own stack took stay away until it is started again.
    let addresses = async |c: &Container| {
        node.endpoints.add_container(c).await.unwrap();
        let run = || Ok(std::process::Command::new("ip").args(["-br", "addr", "show", "eth0"]).output()?.stdout);
        String::from_utf8(in_netns(&c.netns, run).await.unwrap()).unwrap().contains("10.0.0.2/32")
    };
    assert!(addresses(&c).await);
    in_netns(&c.netns, || Ok(std::process::Command::new("ip").args(["addr", "flush", "dev", "eth0"]).status()?))
        .await
        .unwrap();
    assert!(!addresses(&c).await, "taken addresses are back");
    c.own_stack = false;
    assert!(addresses(&c).await);

    // A replaced namespace gets a new pair.
    c.netns = node.netns("replaced").await;
    assert_ne!(node.endpoints.add_container(&c).await.unwrap(), index);
    echo(&c.netns, "new", "[::]:7").await;
    assert!(ask_vrf("atl-vrf100", "10.0.0.2:7").await.is_some_and(|a| a.starts_with("new ")));

    c.ipv6 = Ipv4Addr::LOCALHOST.to_ipv6_mapped();
    assert!(node.endpoints.add_container(&c).await.is_err(), "IPv4-mapped address");
    c.domain = 101;
    assert!(node.endpoints.add_container(&c).await.is_err(), "missing domain");
}

#[tokio::test]
#[ignore = "needs root"]
async fn containers() {
    let mut node = Node::new().await;
    for (id, zone) in [(1, 1), (100, 5), (200, 6)] {
        let d = Domain { id, zone, egress: false, public: false };
        node.endpoints.ensure_domain(d).await.unwrap();
        // As agents before 2.0 did: this drops the local route of the address.
        ip(&format!("addr replace fd00:a7e1::53/128 dev atl-vrf{id} nodad"));
        node.endpoints.ensure_domain(d).await.unwrap();
        node.endpoints.ensure_domain(d).await.unwrap();
    }
    // The node owns 10.0.0.3 itself: domains with that address must not be
    // captured by the host.
    ip("link add up0 type dummy");
    ip("link set up0 up");
    ip("addr add 10.0.0.3/32 dev up0");
    echo(&node.path, "node", "[::]:7").await;

    // Three domains with the same addresses.
    let mut ns = HashMap::new();
    for (name, domain, v4, v6) in [
        ("atla1", 1, "10.0.0.2", "fd10::2"),
        ("atla2", 1, "10.0.0.3", "fd10::3"),
        ("atlp1", 100, "10.0.0.2", "fd10::2"),
        ("atlp2", 100, "10.0.0.3", "fd10::3"),
        ("atlq1", 200, "10.0.0.2", "fd10::2"),
        ("atlq2", 200, "10.0.0.3", "fd10::3"),
    ] {
        let (netns, index) = node.container(name, domain, v4, v6).await;
        // The namespace exists already, so this adds the same container again.
        assert_eq!(node.container(name, domain, v4, v6).await, (netns.clone(), index), "second add_container");
        echo(&netns, name, "[::]:7").await;
        ns.insert(name, netns);
    }

    let host = link(&node, "atlp1").await;
    let vrf = link(&node, "atl-vrf100").await;
    assert_eq!((host.mtu, &host.mac[..], host.controller), (MTU, &HOST_MAC[..], Some(vrf.index)));
    let eth0 = in_netns(&ns["atlp1"], || Ok(ip("link show eth0"))).await.unwrap();
    assert!(eth0.contains("mtu 1329 ") && eth0.contains("link/ether 02:a7:0a:00:00:02 "), "{eth0}");

    for (from, to, want) in [
        ("atla1", "10.0.0.3:7", "atla2 10.0.0.2:"),
        ("atla1", "[fd10::3]:7", "atla2 [fd10::2]:"),
        ("atlp1", "10.0.0.3:7", "atlp2 10.0.0.2:"),
        ("atlp1", "[fd10::3]:7", "atlp2 [fd10::2]:"),
        ("atlq1", "10.0.0.3:7", "atlq2 10.0.0.2:"),
        ("atlq2", "[fd10::2]:7", "atlq1 [fd10::3]:"),
        ("atlp1", "10.0.0.9:7", ""),  // nothing there, no way out
        ("atlp1", "192.0.2.1:7", ""), // no route to host networks
    ] {
        let answer = ask(&ns[from], 0, to).await.map(|(a, _)| a).unwrap_or_default();
        assert!(answer.starts_with(want) && want.is_empty() == answer.is_empty(), "{from} -> {to}: {answer:?}");
    }

    // A host socket bound to a VRF reaches the domain's containers, and
    // containers reach host sockets through the DNS address.
    for (vrf, to, want) in
        [("atl-vrf100", "10.0.0.3:7", "atlp2 169.254.1.53:"), ("atl-vrf200", "[fd10::3]:7", "atlq2 [fd00:a7e1::53]:")]
    {
        let answer = ask_vrf(vrf, to).await.unwrap_or_default();
        assert!(answer.starts_with(want), "bound to {vrf} -> {to}: {answer:?}");
    }
    serve_tcp(&node.path, 5353).await;
    for to in ["169.254.1.53:5353", "[fd00:a7e1::53]:5353"] {
        assert!(dial_tcp(&ns["atlq1"], to).await, "container cannot reach the node at {to}");
    }

    let mut found = node.endpoints.list().await.unwrap();
    found.veths.sort();
    assert_eq!(found.zones, BTreeMap::from([(1, Some(1)), (100, Some(5)), (200, Some(6))]));
    assert_eq!(found.veths, ["atla1", "atla2", "atlp1", "atlp2", "atlq1", "atlq2"]);

    node.endpoints.remove_container("atla2").await.unwrap();
    node.endpoints.remove_container("atla2").await.unwrap();
    assert_eq!(ask(&ns["atla1"], 0, "10.0.0.3:7").await, None, "removed container answered");
    let routes = table_routes(&node, 1001).await;
    assert!(!routes.contains(&"10.0.0.3/32".into()), "route to removed container left: {routes:?}");
}

#[tokio::test]
#[ignore = "needs root"]
async fn namespaces() {
    let name = "atltest-namespaces";
    let path = new_netns(name).await.unwrap();
    let inode = |p: &Path| std::os::unix::fs::MetadataExt::ino(&fs::metadata(p).unwrap());
    let created = inode(&path);
    assert_eq!(new_netns(name).await.unwrap(), path);
    assert_eq!(inode(&path), created, "an existing namespace is kept");
    let current = move || inode(Path::new("/proc/thread-self/ns/net"));
    let before = current();
    assert_ne!(created, before);
    assert_eq!(in_netns(&path, move || Ok(current())).await.unwrap(), created);
    assert_eq!(current(), before, "the calling thread left its namespace");
    delete_netns(name).unwrap();
    delete_netns(name).unwrap();
    assert!(!path.exists());
}
