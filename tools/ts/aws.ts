#!/usr/bin/env bun
// AWS remote e2e topology. Usage: see README.md or run without arguments.
// Safety: everything is created with tag Project=atellar-e2e, and every delete selects by that tag
// and re-checks it on the single resource right before the delete call.
import { $ } from "bun";
import { existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { basename, resolve } from "node:path";
import { NODES, PUBLIC_CIDRS, PUBLIC_PORTS, PUBLIC_SUBNET, REGION, SEGMENTS, TAG, VPC_CIDR, natFor, type Node } from "./topology";

const DIR = resolve(import.meta.dir, "../../.e2e/aws");
const KEY = `${DIR}/id_ed25519`;
const SSH_CONFIG = `${DIR}/ssh_config`;
const STATE = `${DIR}/state.json`;
const PROD_VPC = "vpc-0a49b8720ded44921"; // another project's production VPC in this account
const TAG_FILTER = `Name=tag:${TAG.Key},Values=${TAG.Value}`;
const BUDGET = 2;
mkdirSync(DIR, { recursive: true });
const IPV4_HOURLY = 0.005;
const GP3_GB_HOURLY = 0.08 / 730;
const SNAPSHOT_GB_HOURLY = 0.05 / 730;
const ALPINE_OWNER = "538276064493";
const DEBIAN11 = "/aws/service/debian/release/11/latest/arm64"; // kernel 5.10, the plan's minimum

interface Image { id: string; root: string; user: string; disk: number }
interface NodeState extends Node { id: string; user: string; privateIp: string; segmentIp?: string; publicIp?: string }
interface Charge { id: string; what: string; hourly: number; start: string; end?: string }
interface State { nodes: Record<string, NodeState>; ledger: Charge[] }

const load = (): State => (existsSync(STATE) ? JSON.parse(readFileSync(STATE, "utf8")) : { nodes: {}, ledger: [] });
const save = (s: State) => writeFileSync(STATE, JSON.stringify(s, null, 2));
const now = () => new Date().toISOString();
const charge = (s: State, id: string, what: string, hourly: number) => s.ledger.push({ id, what, hourly, start: now() });
const settle = (s: State, id?: string) => s.ledger.forEach((c) => (c.end ??= !id || c.id === id ? now() : undefined));

async function aws(service: string, ...args: string[]): Promise<any> {
  const r = await $`aws ${service} --region ${REGION} --output json ${args}`.quiet().nothrow();
  if (r.exitCode) throw new Error(`aws ${service} ${args[0]}: ${r.stderr.toString().trim()}`);
  const out = r.stdout.toString().trim();
  return out ? JSON.parse(out) : {};
}
const ec2 = (...args: string[]) => aws("ec2", ...args);

const tagSpec = (name: string, ...types: string[]) =>
  JSON.stringify(types.map((t) => ({ ResourceType: t, Tags: [TAG, { Key: "Name", Value: `atellar-e2e-${name}` }] })));

// Freshly terminated instances release their interfaces with a delay, so deletes retry on
// DependencyViolation.
async function retry<T>(f: () => Promise<T>): Promise<T> {
  for (let i = 0; ; i++) {
    try {
      return await f();
    } catch (e) {
      if (i === 30 || !String(e).includes("DependencyViolation")) throw e;
      await Bun.sleep(10_000);
    }
  }
}

async function until(what: string, ok: () => Promise<boolean>) {
  for (const end = Date.now() + 15 * 60_000; Date.now() < end; await Bun.sleep(10_000)) if (await ok()) return;
  throw new Error(`timed out waiting for ${what}`);
}

// Re-reads the tag of one resource and refuses to continue unless it is ours.
async function verify(id: string) {
  const tags = (await ec2("describe-tags", "--filters", `Name=resource-id,Values=${id}`, `Name=key,Values=${TAG.Key}`)).Tags;
  if (id === PROD_VPC || tags?.[0]?.Value !== TAG.Value) throw new Error(`refusing to touch ${id}: not tagged ${TAG.Key}=${TAG.Value}`);
}

async function del(id: string, ...cmd: string[]) {
  await verify(id);
  await retry(() => ec2(...cmd));
  console.log(`deleted ${id}`);
}

// --- SSH -------------------------------------------------------------------------------------

function writeSshConfig(hosts: { name: string; host: string; user: string; jump?: string }[]) {
  const blocks = hosts.map((h) => `Host ${h.name}\n  HostName ${h.host}\n  User ${h.user}\n${h.jump ? `  ProxyJump ${h.jump}\n` : ""}`);
  writeFileSync(
    SSH_CONFIG,
    [...blocks, `Host *\n  IdentityFile ${KEY}\n  StrictHostKeyChecking no\n  UserKnownHostsFile /dev/null\n  LogLevel ERROR\n  ConnectTimeout 10\n  ServerAliveInterval 30\n  ControlMaster auto\n  ControlPath ${DIR}/cm-%C\n  ControlPersist 5m\n`].join("\n"),
  );
}

async function ssh(node: string, cmd: string, stdin?: Blob) {
  const p = Bun.spawn(["ssh", "-F", SSH_CONFIG, node, cmd], { stdin: stdin ?? "ignore", stdout: "pipe", stderr: "pipe" });
  const [out, err, code] = await Promise.all([new Response(p.stdout).text(), new Response(p.stderr).text(), p.exited]);
  return { code, out: out + err };
}

const waitFor = (node: string, cmd: string) => until(`${node}: ${cmd}`, async () => (await ssh(node, cmd)).code === 0);

async function script(node: string, sudo: string, body: string) {
  const r = await ssh(node, `${sudo} sh -s`, new Blob([body]));
  if (r.code) throw new Error(`${node}: script failed:\n${r.out}`);
}

// --- Node scripts ------------------------------------------------------------------------------

const RUNSC = `for b in runsc containerd-shim-runsc-v1; do
  curl -fsSLo /usr/local/bin/$b https://storage.googleapis.com/gvisor/releases/release/latest/aarch64/$b
  chmod 755 /usr/local/bin/$b
done`;

// Runs once on the Alpine template before the AMI is taken. Docker is in the image but only the
// system VM enables it. wireguard-tools, nftables, iptables, conntrack, iproute2 and tcpdump are for
// debugging only: the agent itself uses netlink.
const TEMPLATE = `set -eux
apk update
apk add containerd runc docker iptables nftables wireguard-tools conntrack-tools iproute2 tcpdump curl doas-sudo-shim openssh-sftp-server
${RUNSC}
modprobe -a wireguard vrf
rc-update add containerd default
sed -i 's/^#\\?rc_cgroup_mode=.*/rc_cgroup_mode="unified"/' /etc/rc.conf
sed -i 's/^#\\?AllowTcpForwarding.*/AllowTcpForwarding yes/' /etc/ssh/sshd_config
rm -f /etc/ssh/ssh_host_*
tiny-cloud --bootstrap reset
`;

// The minimum-kernel node: Debian 11 (kernel 5.10, cgroup v2). Its containerd package is too old,
// so containerd and runc come from upstream static releases.
const DEBIAN = `until curl -fsS https://deb.debian.org/ >/dev/null; do sleep 5; done
apt-get update
apt-get install -y wireguard-tools nftables iptables conntrack iproute2 tcpdump
v=$(curl -fsSLI -o /dev/null -w '%{url_effective}' https://github.com/containerd/containerd/releases/latest); v=\${v##*/v}
curl -fsSL https://github.com/containerd/containerd/releases/download/v$v/containerd-$v-linux-arm64.tar.gz | tar xz -C /usr/local
curl -fsSLo /usr/local/sbin/runc https://github.com/opencontainers/runc/releases/latest/download/runc.arm64
chmod 755 /usr/local/sbin/runc
curl -fsSLo /etc/systemd/system/containerd.service https://raw.githubusercontent.com/containerd/containerd/v$v/containerd.service
systemctl daemon-reload
systemctl enable --now containerd
${RUNSC}`;

// Gives every secondary interface its address without a default route, so segment traffic stays
// on the segment and everything else leaves through the primary interface.
const SECONDARY_NICS = `t=$(curl -fsS -X PUT http://169.254.169.254/latest/api/token -H 'X-aws-ec2-metadata-token-ttl-seconds: 300')
md() { curl -fsS -H "X-aws-ec2-metadata-token: $t" http://169.254.169.254/latest/meta-data/network/interfaces/macs/$1; }
for mac in $(md); do
  mac=\${mac%/}
  [ "$(md $mac/device-number)" = 0 ] && continue
  dev=$(basename $(dirname $(grep -l "$mac" /sys/class/net/*/address)))
  ip link set $dev up
  ip addr replace $(md $mac/local-ipv4s | head -1)/$(md $mac/subnet-ipv4-cidr-block | cut -d/ -f2) dev $dev
  while ip route del default dev $dev 2>/dev/null; do :; done
done`;

// cone: plain MASQUERADE keeps the source port, so hole punching works.
// symmetric: --random-fully picks a new port per destination, so hole punching fails and the
// pair has to be relayed.
// Like a home router's firewall, unsolicited UDP to the NAT itself is dropped before conntrack
// confirms it; a confirmed entry would steal the port of the mapping a hole punch is about to
// create (SSH to the NAT stays open).
const natScript = (mode: string) => `sysctl -qw net.ipv4.ip_forward=1
iptables -D INPUT ! -s ${VPC_CIDR} -p udp -m conntrack --ctstate NEW -j DROP 2>/dev/null || true
iptables -A INPUT ! -s ${VPC_CIDR} -p udp -m conntrack --ctstate NEW -j DROP
iptables -t nat -F POSTROUTING
iptables -t nat -A POSTROUTING -s ${VPC_CIDR} ! -d ${VPC_CIDR} -j MASQUERADE${mode === "symmetric" ? " --random-fully" : ""}
conntrack -F 2>/dev/null || true`;

const userData = (n: Node, debian: boolean) => `#!/bin/sh
set -eux
hostname ${n.name}
echo ${n.name} > /etc/hostname
${SECONDARY_NICS}
${debian ? DEBIAN : ""}
${n.role === "system" ? "rc-update add docker default\nrc-service docker start" : ""}
${n.role === "nat" ? natScript("cone") : ""}
touch /run/atellar-ready
`;

// --- up ----------------------------------------------------------------------------------------

async function cheapestAz() {
  const types = [...new Set(NODES.map((n) => n.type))];
  const hist = (await ec2("describe-spot-price-history", "--instance-types", ...types, "--product-descriptions", "Linux/UNIX", "--start-time", now())).SpotPriceHistory;
  const prices: Record<string, Record<string, number>> = {};
  for (const h of hist) (prices[h.AvailabilityZone] ??= {})[h.InstanceType] = Number(h.SpotPrice);
  const total = (az: string) => NODES.reduce((s, n) => s + (prices[az][n.type] ?? Infinity), 0);
  const az = Object.keys(prices).sort((a, b) => total(a) - total(b))[0];
  return { az, price: prices[az] };
}

async function image(id: string, user: string): Promise<Image> {
  const img = (await ec2("describe-images", "--image-ids", id)).Images[0];
  return { id, user, root: img.RootDeviceName, disk: img.BlockDeviceMappings[0].Ebs.VolumeSize };
}

async function launch(name: string, img: Image, type: string, disk: number, nics: { subnet: string; sgs: string[]; publicIp?: boolean }[], data?: string) {
  const args = [
    "run-instances", "--image-id", img.id, "--instance-type", type, "--key-name", "atellar-e2e",
    "--instance-market-options", JSON.stringify({ MarketType: "spot", SpotOptions: { SpotInstanceType: "one-time", InstanceInterruptionBehavior: "terminate" } }),
    // AssociatePublicIpAddress may only be present on single-interface launches.
    "--network-interfaces", JSON.stringify(nics.map((n, i) => ({ DeviceIndex: i, SubnetId: n.subnet, Groups: n.sgs, DeleteOnTermination: true, ...(n.publicIp && { AssociatePublicIpAddress: true }) }))),
    "--block-device-mappings", JSON.stringify([{ DeviceName: img.root, Ebs: { VolumeSize: Math.max(disk, img.disk), VolumeType: "gp3", DeleteOnTermination: true } }]),
    "--metadata-options", "HttpTokens=required,HttpEndpoint=enabled",
    "--tag-specifications", tagSpec(name, "instance", "volume", "network-interface", "spot-instances-request"),
  ];
  if (data) args.push("--user-data", data);
  return (await ec2(...args)).Instances[0].InstanceId as string;
}

const instances = async (...ids: string[]) =>
  (await ec2("describe-instances", "--instance-ids", ...ids)).Reservations.flatMap((r: any) => r.Instances);

async function up(minKernel?: string) {
  const s = load();
  if (minKernel && NODES.find((n) => n.name === minKernel)?.role !== "worker") throw new Error(`--min-kernel needs a worker name`);
  if (Object.keys(s.nodes).length || (await ec2("describe-vpcs", "--filters", TAG_FILTER)).Vpcs.length) throw new Error("already up: run down first");

  const operator = (await (await fetch("https://checkip.amazonaws.com")).text()).trim();
  const { az, price } = await cheapestAz();
  console.log(`zone ${az}, operator ${operator}`);
  const alpineId = (await ec2("describe-images", "--owners", ALPINE_OWNER, "--filters", "Name=architecture,Values=arm64", "Name=name,Values=alpine-3.*-aarch64-uefi-tiny-r0")).Images
    .map((i: any) => i.Name + " " + i.ImageId).sort((a: string, b: string) => a.localeCompare(b, undefined, { numeric: true })).at(-1).split(" ")[1];
  const debian = minKernel ? await image((await aws("ssm", "get-parameter", "--name", DEBIAN11)).Parameter.Value, "admin") : undefined;

  // Network.
  const vpc = (await ec2("create-vpc", "--cidr-block", VPC_CIDR, "--tag-specifications", tagSpec("vpc", "vpc"))).Vpc.VpcId;
  const defaults = [
    (await ec2("describe-route-tables", "--filters", `Name=vpc-id,Values=${vpc}`)).RouteTables[0].RouteTableId,
    (await ec2("describe-security-groups", "--filters", `Name=vpc-id,Values=${vpc}`)).SecurityGroups[0].GroupId,
    (await ec2("describe-network-acls", "--filters", `Name=vpc-id,Values=${vpc}`)).NetworkAcls[0].NetworkAclId,
  ];
  await ec2("create-tags", "--resources", ...defaults, "--tags", JSON.stringify([TAG, { Key: "Name", Value: "atellar-e2e-default" }]));
  const igw = (await ec2("create-internet-gateway", "--tag-specifications", tagSpec("igw", "internet-gateway"))).InternetGateway.InternetGatewayId;
  await ec2("attach-internet-gateway", "--internet-gateway-id", igw, "--vpc-id", vpc);
  const subnet = async (name: string, cidr: string) =>
    (await ec2("create-subnet", "--vpc-id", vpc, "--cidr-block", cidr, "--availability-zone", az, "--tag-specifications", tagSpec(name, "subnet"))).Subnet.SubnetId as string;
  const routeTable = async (name: string, subnetId: string, target: string[]) => {
    const rt = (await ec2("create-route-table", "--vpc-id", vpc, "--tag-specifications", tagSpec(name, "route-table"))).RouteTable.RouteTableId;
    await ec2("create-route", "--route-table-id", rt, "--destination-cidr-block", "0.0.0.0/0", ...target);
    await ec2("associate-route-table", "--route-table-id", rt, "--subnet-id", subnetId);
  };
  const pubSubnet = await subnet("public", PUBLIC_SUBNET);
  await routeTable("public", pubSubnet, ["--gateway-id", igw]);
  const segSubnet: Record<string, string> = {};
  for (const [seg, cidr] of Object.entries(SEGMENTS)) segSubnet[seg] = await subnet(seg, cidr);

  // Security groups. Segment isolation lives here: a segment group only admits its own members,
  // and the public group only admits non-10/8 sources, i.e. traffic that came through a public IP.
  const sg = async (name: string, perms: (self: string) => object[]) => {
    const id = (await ec2("create-security-group", "--group-name", `atellar-e2e-${name}`, "--description", `atellar e2e ${name}`, "--vpc-id", vpc, "--tag-specifications", tagSpec(name, "security-group"))).GroupId;
    await ec2("authorize-security-group-ingress", "--group-id", id, "--ip-permissions", JSON.stringify(perms(id)));
    return id as string;
  };
  const fromPublic = PUBLIC_CIDRS.map((c) => ({ CidrIp: c }));
  const pub = await sg("public", () => [
    { IpProtocol: "tcp", FromPort: 22, ToPort: 22, IpRanges: [{ CidrIp: `${operator}/32` }] },
    { IpProtocol: "icmp", FromPort: -1, ToPort: -1, IpRanges: fromPublic },
    ...PUBLIC_PORTS.map((p) => ({ IpProtocol: p.proto, FromPort: p.from, ToPort: p.to, IpRanges: fromPublic })),
  ]);
  const segSg: Record<string, string> = {};
  for (const seg of Object.keys(SEGMENTS)) {
    segSg[seg] = await sg(seg, (self) => [
      { IpProtocol: "-1", UserIdGroupPairs: [{ GroupId: self }] },
      { IpProtocol: "tcp", FromPort: 22, ToPort: 22, IpRanges: [{ CidrIp: VPC_CIDR }] }, // SSH via the system VM
      // Whatever a NAT forwards from the internet: the NAT instance alone decides NAT behavior.
      { IpProtocol: "udp", FromPort: 0, ToPort: 65535, IpRanges: fromPublic },
    ]);
  }

  const key = await ec2("create-key-pair", "--key-name", "atellar-e2e", "--key-type", "ed25519", "--tag-specifications", tagSpec("key", "key-pair"));
  writeFileSync(KEY, key.KeyMaterial, { mode: 0o600 });

  // Template -> AMI.
  const alpine = await image(alpineId, "alpine");
  const tpl = await launch("template", alpine, "t4g.micro", 4, [{ subnet: pubSubnet, sgs: [pub], publicIp: true }]);
  charge(s, tpl, "template t4g.micro + 4 GB gp3 + IPv4", price["t4g.micro"] + 4 * GP3_GB_HOURLY + IPV4_HOURLY);
  save(s);
  await ec2("wait", "instance-running", "--instance-ids", tpl);
  writeSshConfig([{ name: "template", host: (await instances(tpl))[0].PublicIpAddress, user: "alpine" }]);
  await waitFor("template", "true");
  console.log("provisioning template");
  await script("template", "doas", TEMPLATE);
  const ami = (await ec2("create-image", "--instance-id", tpl, "--name", `atellar-e2e-${Date.now()}`, "--tag-specifications", tagSpec("template", "image", "snapshot"))).ImageId;
  charge(s, ami, "AMI snapshot (4 GB upper bound)", 4 * SNAPSHOT_GB_HOURLY);
  save(s);
  await until(`AMI ${ami}`, async () => {
    const st = (await ec2("describe-images", "--image-ids", ami)).Images[0].State;
    if (st === "failed") throw new Error(`AMI ${ami} failed`);
    return st === "available";
  });
  await ec2("terminate-instances", "--instance-ids", tpl);
  settle(s, tpl);
  const base = { ...alpine, id: ami, disk: 4 };

  // Nodes.
  const nics = (n: Node) =>
    n.public
      ? [{ subnet: pubSubnet, sgs: n.role === "nat" ? [pub, segSg[n.segment!]] : [pub] }, ...(n.role === "worker" && n.segment ? [{ subnet: segSubnet[n.segment], sgs: [segSg[n.segment]] }] : [])]
      : [{ subnet: segSubnet[n.segment!], sgs: [segSg[n.segment!]] }];
  const ids: Record<string, string> = {};
  for (const n of NODES) {
    const img = n.name === minKernel && debian ? debian : base;
    ids[n.name] = await launch(n.name, img, n.type, n.disk, nics(n), userData(n, img !== base));
    s.nodes[n.name] = { ...n, id: ids[n.name], user: img.user, privateIp: "" };
    charge(s, ids[n.name], `${n.name} ${n.type} + ${Math.max(n.disk, img.disk)} GB gp3`, price[n.type] + Math.max(n.disk, img.disk) * GP3_GB_HOURLY);
  }
  save(s);
  await ec2("wait", "instance-running", "--instance-ids", ...Object.values(ids));
  const described = await instances(...Object.values(ids));

  for (const n of Object.values(s.nodes)) {
    const inst = described.find((i: any) => i.InstanceId === n.id);
    const eni = (subnetId: string) => inst.NetworkInterfaces.find((e: any) => e.SubnetId === subnetId);
    const primary = inst.NetworkInterfaces.find((e: any) => e.Attachment.DeviceIndex === 0);
    n.privateIp = primary.PrivateIpAddress;
    if (n.role === "worker" && n.segment) n.segmentIp = eni(segSubnet[n.segment]).PrivateIpAddress;
    if (n.role === "nat") {
      await ec2("modify-network-interface-attribute", "--network-interface-id", primary.NetworkInterfaceId, "--no-source-dest-check");
      await routeTable(n.segment!, segSubnet[n.segment!], ["--network-interface-id", primary.NetworkInterfaceId]);
    }
    if (n.public) {
      const eip = await ec2("allocate-address", "--domain", "vpc", "--tag-specifications", tagSpec(n.name, "elastic-ip"));
      charge(s, eip.AllocationId, `${n.name} IPv4`, IPV4_HOURLY);
      await ec2("associate-address", "--allocation-id", eip.AllocationId, "--network-interface-id", primary.NetworkInterfaceId);
      n.publicIp = eip.PublicIp;
    }
  }
  save(s);
  writeNodesSshConfig(s);

  console.log("waiting for nodes");
  await Promise.all(Object.keys(s.nodes).map((n) => waitFor(n, "test -f /run/atellar-ready")));
  await check(s);
  await status();
}

function writeNodesSshConfig(s: State) {
  writeSshConfig(Object.values(s.nodes).map((n) => ({ name: n.name, host: n.publicIp ?? n.privateIp, user: n.user, jump: n.publicIp ? undefined : "system" })));
}

// Proves the topology: NATed workers egress through their own NAT, and private addresses are
// reachable only inside the same segment.
async function check(s: State) {
  const workers = Object.values(s.nodes).filter((n) => n.role === "worker");
  const failures: string[] = [];
  await Promise.all(workers.map(async (a) => {
    if (!a.publicIp) {
      const seen = (await ssh(a.name, "curl -fsS https://checkip.amazonaws.com")).out.trim();
      const nat = s.nodes[natFor(a)!.name].publicIp;
      if (seen !== nat) failures.push(`${a.name} egresses as ${seen}, want ${nat}`);
    }
    for (const b of workers.filter((b) => b !== a)) {
      for (const target of new Set([b.privateIp, b.segmentIp ?? b.privateIp])) {
        const want = !!a.segment && a.segment === b.segment && target === b.segmentIp;
        const got = (await ssh(a.name, `ping -c1 -W2 ${target}`)).code === 0;
        if (got !== want) failures.push(`${a.name} -> ${b.name} ${target}: reachable=${got}, want ${want}`);
      }
    }
  }));
  if (failures.length) throw new Error(`topology check failed:\n${failures.join("\n")}`);
  console.log("topology check passed (NAT egress, segment isolation)");
}

// --- down ----------------------------------------------------------------------------------------

async function down() {
  const s = load();
  const insts = (await ec2("describe-instances", "--filters", TAG_FILTER, "Name=instance-state-name,Values=pending,running,stopping,stopped,shutting-down"))
    .Reservations.flatMap((r: any) => r.Instances.map((i: any) => i.InstanceId));
  for (const id of insts) await verify(id);
  if (insts.length) {
    await ec2("terminate-instances", "--instance-ids", ...insts);
    console.log(`terminating ${insts.join(" ")}`);
    await ec2("wait", "instance-terminated", "--instance-ids", ...insts);
  }
  for (const a of (await ec2("describe-addresses", "--filters", TAG_FILTER)).Addresses) await del(a.AllocationId, "release-address", "--allocation-id", a.AllocationId);
  for (const i of (await ec2("describe-images", "--owners", "self", "--filters", TAG_FILTER)).Images) await del(i.ImageId, "deregister-image", "--image-id", i.ImageId);
  for (const sn of (await ec2("describe-snapshots", "--owner-ids", "self", "--filters", TAG_FILTER)).Snapshots) await del(sn.SnapshotId, "delete-snapshot", "--snapshot-id", sn.SnapshotId);
  for (const k of (await ec2("describe-key-pairs", "--filters", TAG_FILTER)).KeyPairs) await del(k.KeyPairId, "delete-key-pair", "--key-pair-id", k.KeyPairId);
  for (const v of (await ec2("describe-vpcs", "--filters", TAG_FILTER)).Vpcs) {
    const inVpc = [TAG_FILTER, `Name=vpc-id,Values=${v.VpcId}`];
    for (const e of (await ec2("describe-network-interfaces", "--filters", ...inVpc)).NetworkInterfaces) await del(e.NetworkInterfaceId, "delete-network-interface", "--network-interface-id", e.NetworkInterfaceId);
    for (const g of (await ec2("describe-security-groups", "--filters", ...inVpc)).SecurityGroups) if (g.GroupName !== "default") await del(g.GroupId, "delete-security-group", "--group-id", g.GroupId);
    for (const sn of (await ec2("describe-subnets", "--filters", ...inVpc)).Subnets) await del(sn.SubnetId, "delete-subnet", "--subnet-id", sn.SubnetId);
    for (const rt of (await ec2("describe-route-tables", "--filters", ...inVpc)).RouteTables) if (!rt.Associations?.some((a: any) => a.Main)) await del(rt.RouteTableId, "delete-route-table", "--route-table-id", rt.RouteTableId);
    for (const g of (await ec2("describe-internet-gateways", "--filters", TAG_FILTER, `Name=attachment.vpc-id,Values=${v.VpcId}`)).InternetGateways) {
      await verify(g.InternetGatewayId);
      await ec2("detach-internet-gateway", "--internet-gateway-id", g.InternetGatewayId, "--vpc-id", v.VpcId);
      await del(g.InternetGatewayId, "delete-internet-gateway", "--internet-gateway-id", g.InternetGatewayId);
    }
    await del(v.VpcId, "delete-vpc", "--vpc-id", v.VpcId);
  }
  settle(s);
  s.nodes = {};
  save(s);
  for (const f of [KEY, SSH_CONFIG]) rmSync(f, { force: true });
  cost();
}

// --- status, cost, ssh, run, push, nat -------------------------------------------------------------

async function status() {
  const s = load();
  const live = (await ec2("describe-instances", "--filters", TAG_FILTER, "Name=instance-state-name,Values=pending,running,shutting-down,stopping,stopped"))
    .Reservations.flatMap((r: any) => r.Instances);
  console.table(Object.values(s.nodes).map((n) => ({
    node: n.name, cluster: n.cluster ?? "-", segment: n.segment ?? "-", public: n.publicIp ?? "-", private: n.privateIp, segmentIp: n.segmentIp ?? "-",
    nat: n.role === "worker" && !n.public ? natFor(n)!.name : "-", relay: n.relay ? "yes" : "-",
    state: live.find((i: any) => i.InstanceId === n.id)?.State.Name ?? "gone",
  })));
  const orphans = live.filter((i: any) => !Object.values(s.nodes).some((n) => n.id === i.InstanceId));
  if (orphans.length) console.log(`tagged instances not in state: ${orphans.map((i: any) => i.InstanceId).join(" ")}`);
  cost(true);
}

function cost(totalOnly = false) {
  const { ledger } = load();
  let total = 0;
  for (const c of ledger) {
    const h = (Date.parse(c.end ?? now()) - Date.parse(c.start)) / 3_600_000;
    total += h * c.hourly;
    if (!totalOnly) console.log(`${c.what.padEnd(48)} ${h.toFixed(2).padStart(7)} h  $${(h * c.hourly).toFixed(4)}${c.end ? "" : "  (running)"}`);
  }
  const hourly = ledger.filter((c) => !c.end).reduce((s, c) => s + c.hourly, 0);
  console.log(`spent ~$${total.toFixed(3)} of $${BUDGET}, now $${hourly.toFixed(4)}/h`);
}

// Targets: "all" (system + workers), "workers", a cluster ("c1"), or comma-separated node names.
function targets(spec: string) {
  const nodes = Object.values(load().nodes);
  const picked = nodes.filter((n) => spec === "all" ? n.role !== "nat" : spec === "workers" ? n.role === "worker" : n.cluster === spec || spec.split(",").includes(n.name));
  if (!picked.length) throw new Error(`no nodes match ${spec}`);
  return picked.map((n) => n.name);
}

async function onEach(spec: string, f: (node: string) => Promise<{ code: number; out: string }>) {
  const results = await Promise.all(targets(spec).map(async (n) => ({ n, ...(await f(n)) })));
  for (const r of results) console.log(`--- ${r.n} (exit ${r.code})\n${r.out.trimEnd()}`);
  process.exitCode = results.some((r) => r.code) ? 1 : 0;
}

const [cmd, ...args] = process.argv.slice(2);
const flag = (name: string) => { const i = args.indexOf(name); return i < 0 ? undefined : args.splice(i, 2)[1]; };
switch (cmd) {
  case "up": await up(flag("--min-kernel")); break;
  case "down": await down(); break;
  case "status": await status(); break;
  case "cost": cost(); break;
  case "ssh": process.exitCode = await Bun.spawn(["ssh", "-F", SSH_CONFIG, ...args], { stdio: ["inherit", "inherit", "inherit"] }).exited; break;
  case "run": await onEach(args[0], (n) => ssh(n, args.slice(1).join(" "))); break;
  case "push": {
    const to = flag("--to") ?? "all";
    const dest = flag("--dest") ?? `/usr/local/bin/${basename(args[0])}`;
    await onEach(to, (n) => ssh(n, `sudo sh -c "cat > '${dest}.tmp' && chmod 755 '${dest}.tmp' && mv '${dest}.tmp' '${dest}'"`, Bun.file(args[0])));
    break;
  }
  case "nat": {
    if (load().nodes[args[0]]?.role !== "nat" || !["cone", "symmetric"].includes(args[1])) throw new Error("usage: nat <nat-a|nat-b> cone|symmetric");
    await script(args[0], "sudo", natScript(args[1]));
    console.log(`${args[0]} is now ${args[1]}`);
    break;
  }
  default:
    console.log(`usage: bun tools/ts/aws.ts <command>
  up [--min-kernel <worker>]   build the template AMI and the whole topology
  status                       node table, instance states, spend
  ssh <node> [cmd]             interactive ssh (NATed workers jump through system)
  run <targets> <cmd>          run cmd on targets in parallel
  push <file> [--to <targets>] [--dest <path>]   copy a file (default /usr/local/bin/<name>, mode 755)
  nat <nat-a|nat-b> cone|symmetric   switch NAT behavior (hole punching vs. relay)
  down                         delete everything tagged Project=atellar-e2e
  cost                         spend per item and total
targets: all (system + workers), workers, c1|c2|c3, or node names separated by commas`);
}
