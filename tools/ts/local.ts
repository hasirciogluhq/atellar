// Local e2e topology: the nodes of topology.ts as privileged Docker containers on this machine,
// for fast tests before AWS. README.md describes the commands.
//
// Networks: one "public" bridge (every public node's address, Hub and Managers, internet through
// Docker) and one internal bridge per segment (no route out, no route to other segments). A
// worker without a public address lives only in its segment and leaves through that segment's
// NAT container, like on AWS.
import { mkdirSync, writeFileSync } from "node:fs";
import { NODES, SEGMENTS, natFor, type Node } from "./topology";

const LABEL = "atellar-e2e=local";
const P = "atl-e2e"; // name prefix of every container and network
const DIR = ".e2e/local";
const CLI = `${DIR}/atellar`;
const IMAGE = "atellar:e2e";
const NODE_IMAGE = "atellar-node:e2e";
const ADMIN = "e2e-admin";
const SECRET_KEY = Buffer.alloc(32, 7).toString("base64");

const PUBLIC = "10.91.0.0/24";
const SEG: Record<string, string> = { "seg-a": "10.91.1.0/24", "seg-b": "10.91.2.0/24" };
if (Object.keys(SEG).join() !== Object.keys(SEGMENTS).join()) throw new Error("local segments differ from topology.ts");
const ip = (cidr: string, host: number) => cidr.replace(/\.0\/24$/, `.${host}`);

const HUB = ip(PUBLIC, 2);
const POSTGRES = ip(PUBLIC, 3);
const PEBBLE = ip(PUBLIC, 4);
const CLUSTERS = [...new Set(NODES.flatMap((n) => (n.cluster ? [n.cluster] : [])))];
const managerIP = (c: string) => ip(PUBLIC, 10 + CLUSTERS.indexOf(c));
const nodeIndex = (n: Node) => 20 + NODES.indexOf(n);
const publicIP = (n: Node) => ip(PUBLIC, nodeIndex(n));
const segmentIP = (n: Node) => ip(SEG[n.segment!], nodeIndex(n));
// Ingress nodes: the relays of the first two clusters.
const INGRESS = new Set(["c1-w1", "c2-w1"]);

// --- Docker ------------------------------------------------------------------------------------

async function sh(cmd: string[], opts: { stdin?: Blob; check?: boolean } = {}) {
  const p = Bun.spawn(cmd, { stdin: opts.stdin ?? "ignore", stdout: "pipe", stderr: "pipe" });
  const [out, err, code] = await Promise.all([new Response(p.stdout).text(), new Response(p.stderr).text(), p.exited]);
  if (code && opts.check !== false) throw new Error(`${cmd.join(" ")}: exit ${code}\n${out}${err}`);
  return { code, out: out.trim(), err: err.trim() };
}

const docker = (...args: string[]) => sh(["docker", ...args]);
export const exec = (node: string, cmd: string) => sh(["docker", "exec", `${P}-${node}`, "sh", "-c", cmd], { check: false });

async function until(what: string, ok: () => Promise<boolean>, minutes = 3) {
  for (const end = Date.now() + minutes * 60_000; Date.now() < end; await Bun.sleep(1000)) if (await ok()) return;
  throw new Error(`timed out waiting for ${what}`);
}

// cli runs the operator CLI built for this machine against the local Hub.
export async function cli(...args: string[]) {
  const p = Bun.spawn([CLI, ...args], { env: { ...process.env, ATELLAR_CONFIG: `${DIR}/config.json` }, stdout: "pipe", stderr: "pipe" });
  const [out, err, code] = await Promise.all([new Response(p.stdout).text(), new Response(p.stderr).text(), p.exited]);
  if (code) throw new Error(`atellar ${args.join(" ")}: ${err || out}`);
  return out;
}

// --- Commands ----------------------------------------------------------------------------------

async function build() {
  mkdirSync(DIR, { recursive: true });
  const version = `e2e-${Date.now()}`;
  await Promise.all([
    docker("build", "-q", "--build-arg", `VERSION=${version}`, "-t", IMAGE, "."),
    docker("build", "-q", "--build-arg", `VERSION=${version}`, "--target", "node", "-t", NODE_IMAGE, "."),
    sh(["go", "build", "-o", CLI, "./cmd/atellar"]),
  ]);
  console.log(`built ${IMAGE}, ${NODE_IMAGE} and ${CLI}`);
}

async function run(name: string, networks: { net: string; ip: string }[], image: string, args: string[], extra: string[] = []) {
  const [first, ...rest] = networks;
  await docker("run", "-d", "--name", `${P}-${name}`, "--hostname", name, "--label", LABEL,
    "--network", `${P}-${first.net}`, "--ip", first.ip, ...extra, image, ...args);
  for (const n of rest) await docker("network", "connect", "--ip", n.ip, `${P}-${n.net}`, `${P}-${name}`);
}

async function up() {
  await build();
  await docker("network", "create", "--label", LABEL, "--subnet", PUBLIC, `${P}-public`);
  for (const [seg, cidr] of Object.entries(SEG)) await docker("network", "create", "--label", LABEL, "--internal", "--subnet", cidr, `${P}-${seg}`);

  // Control plane: Postgres for the Hub and cluster c1 (c2, c3 use the memory store).
  await run("postgres", [{ net: "public", ip: POSTGRES }], "postgres:16-alpine", [], ["-e", "POSTGRES_PASSWORD=atellar", "-e", "POSTGRES_DB=hub"]);
  await until("postgres", async () => (await exec("postgres", "pg_isready -U postgres")).code === 0);
  await until("postgres db", async () => (await exec("postgres", "psql -U postgres -c 'create database c1'")).code === 0);
  const pg = (db: string) => `postgres://postgres:atellar@${POSTGRES}:5432/${db}?sslmode=disable`;
  // ACME test server for the ingress certificates; it skips validation, so test host names
  // need no DNS. Ingress nodes reach it as "pebble", a name in its certificate.
  await run("pebble", [{ net: "public", ip: PEBBLE }], "ghcr.io/letsencrypt/pebble:latest", [],
    ["--network-alias", "pebble", "-e", "PEBBLE_VA_ALWAYS_VALID=1", "-e", "PEBBLE_VA_NOSLEEP=1"]);
  await docker("cp", `${P}-pebble:/test/certs/pebble.minica.pem`, `${DIR}/pebble.pem`);
  await run("hub", [{ net: "public", ip: HUB }], IMAGE,
    ["hub", "run", "--database-url", pg("hub"), "--admin-token", ADMIN, "--secret-key", SECRET_KEY, "--system-image", `docker.io/library/${IMAGE}`,
      "--acme-directory", "https://pebble:14000/dir", "--acme-ca", "/etc/atellar/pebble.pem"],
    ["-p", "127.0.0.1:7440:7440", "-v", `${process.cwd()}/${DIR}/pebble.pem:/etc/atellar/pebble.pem:ro`]);
  let caHash = "";
  await until("hub", async () => {
    caHash = (await docker("logs", `${P}-hub`)).err.match(/ca=(sha256:[0-9a-f]+)/)?.[1] ?? "";
    return caHash !== "";
  });
  await until("login", async () => {
    try {
      await cli("login", "--hub", "127.0.0.1:7440", "--token", ADMIN, "--ca-cert-hash", caHash, "--name", "local");
      return true;
    } catch {
      return false;
    }
  });

  for (const c of CLUSTERS) {
    await cli("clusters", "create", c, "--label", `name=${c}`);
    const join = (await cli("join-tokens", "create", "--kind", "manager", "--cluster", c)).trim().split(/\s+/);
    const token = join[join.indexOf("--token") + 1];
    const db = c === "c1" ? ` --database-url '${pg("c1")}'` : "";
    await run(`manager-${c}`, [{ net: "public", ip: managerIP(c) }], IMAGE, [
      "-c",
      `atellar manager join --hub ${HUB}:7440 --token ${token} --ca-cert-hash ${caHash} && exec atellar manager run --advertise ${managerIP(c)}:7441${db}`,
    ], ["--entrypoint", "sh"]);
  }

  // NATs: one per segment, between the segment and the public network.
  for (const n of NODES.filter((n) => n.role === "nat")) {
    const cidr = SEG[n.segment!];
    await run(n.name, [{ net: "public", ip: publicIP(n) }, { net: n.segment!, ip: ip(cidr, 2) }], "alpine:3.22", ["sleep", "infinity"], ["--cap-add", "NET_ADMIN", "--sysctl", "net.ipv4.ip_forward=1"]);
    await exec(n.name, "apk add -q iptables conntrack-tools curl");
    await nat(n.name, "cone");
  }

  // Workers. Public ones keep the public network's default route; NATed ones get their NAT's.
  const workers = NODES.filter((n) => n.role === "worker");
  for (const n of workers) {
    const nets = [...(n.public ? [{ net: "public", ip: publicIP(n) }] : []), ...(n.segment ? [{ net: n.segment, ip: segmentIP(n) }] : [])];
    // containerd's snapshots need a real filesystem: overlay on the container's overlay fails.
    await run(n.name, nets, NODE_IMAGE, [], ["--privileged", "--cgroupns", "private", "-v", "/var/lib/containerd"]);
    const gw = n.public ? ip(PUBLIC, 1) : ip(SEG[n.segment!], 2);
    // Docker's resolver does not answer outside names on internal networks.
    const dns = n.public ? "" : " && echo 'nameserver 1.1.1.1' > /etc/resolv.conf";
    const r = await exec(n.name, `ip route replace default via ${gw}${dns}`);
    if (r.code) throw new Error(`${n.name}: ${r.err}`);
  }
  // The system image for the DNS and ingress DaemonSets, without a registry.
  const tar = `${DIR}/image.tar`;
  await docker("save", "-o", tar, IMAGE);
  await Promise.all(workers.map(async (n) => {
    await until(`${n.name} containerd`, async () => (await exec(n.name, "ctr version")).code === 0);
    await sh(["docker", "exec", "-i", `${P}-${n.name}`, "ctr", "-n", "atellar", "images", "import", "-"], { stdin: Bun.file(tar) });
  }));

  for (const n of workers) {
    const token = (await cli("join-tokens", "create", "--cluster", n.cluster!)).match(/--token (\S+)/)![1];
    const labels = [n.relay && "atellar.io/relay=true", INGRESS.has(n.name) && "atellar.io/ingress=true"].filter(Boolean).map((l) => ` --label ${l}`).join("");
    const r = await exec(n.name, `atellar agent join --manager ${managerIP(n.cluster!)}:7441 --token ${token} --ca-cert-hash ${caHash} --name ${n.name}${labels}`);
    if (r.code) throw new Error(`${n.name}: join: ${r.out}${r.err}`);
  }
  writeFileSync(`${DIR}/state.json`, JSON.stringify({ caHash }, null, 2));
  await until("all nodes ready", async () => {
    const nodes = JSON.parse(`[${(await cli("-o", "json", "nodes", "list")).trim().replace(/\}\n\{/g, "},{")}]`);
    return nodes.length === workers.length && nodes.every((n: any) => n.status?.state === "NODE_STATE_READY");
  });
  await status();
}

// nat switches a NAT between keeping source ports (cone: hole punching works) and picking a
// random port per destination (symmetric: pairs behind it need a relay).
export async function nat(name: string, mode: "cone" | "symmetric") {
  const n = NODES.find((x) => x.name === name && x.role === "nat");
  if (!n) throw new Error(`no NAT ${name}`);
  const cidr = SEG[n.segment!];
  // Like a home router's firewall, unsolicited UDP to the NAT itself is dropped before
  // conntrack confirms them; a confirmed entry would steal the port of the mapping a hole punch
  // is about to create. Flushing conntrack drops existing mappings, so the new mode applies at once.
  const r = await exec(name, [
    `iptables -F INPUT && iptables -A INPUT ! -s ${cidr} -p udp -m conntrack --ctstate NEW -j DROP`,
    `iptables -t nat -F POSTROUTING && iptables -t nat -A POSTROUTING -s ${cidr} ! -d ${cidr} -j MASQUERADE${mode === "symmetric" ? " --random-fully" : ""}`,
    "conntrack -F",
  ].join(" && "));
  if (r.code) throw new Error(r.err);
  console.log(`${name}: ${mode}`);
}

// down removes only what carries the e2e label.
async function down() {
  const ids = (await docker("ps", "-aq", "--filter", `label=${LABEL}`)).out.split("\n").filter(Boolean);
  if (ids.length) await docker("rm", "-f", "-v", ...ids);
  const nets = (await docker("network", "ls", "-q", "--filter", `label=${LABEL}`)).out.split("\n").filter(Boolean);
  if (nets.length) await docker("network", "rm", ...nets);
  console.log(`removed ${ids.length} containers, ${nets.length} networks`);
}

async function status() {
  console.log(await cli("clusters", "list"));
  console.log(await cli("nodes", "list"));
}

async function main() {
  const [cmd, ...args] = Bun.argv.slice(2);
  switch (cmd) {
    case "build": return build();
    case "up": return up();
    case "down": return down();
    case "status": return status();
    case "nat": return nat(args[0], args[1] as "cone" | "symmetric");
    case "exec": {
      const r = await exec(args[0], args.slice(1).join(" "));
      console.log(r.out + (r.err ? `\n${r.err}` : ""));
      return;
    }
    case "logs": {
      const r = await exec(args[0], "cat /var/log/atellar/agent.log");
      console.log(r.out);
      return;
    }
    default:
      console.log("usage: bun tools/ts/local.ts build|up|down|status|nat <nat-a|nat-b> <cone|symmetric>|exec <node> <cmd>|logs <node>");
  }
}

if (import.meta.main) await main();
export const nodeIP = (name: string) => publicIP(NODES.find((n) => n.name === name)!);
