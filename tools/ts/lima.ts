// The Lima e2e topology: one Alpine VM per node of topology.ts on this machine, each with its
// own kernel, all cloned from one template VM that holds every package. This file builds the VMs
// and their networks and hands them to deploy.ts, which deploys Atellar on them and gives the
// checks access. README.md describes the commands.
//
// Networks are Lima user-v2 networks (no root): "public" and one per segment. Each has its own
// gateway to the internet, but a node only routes through the public one: a worker without a
// public address has a single interface in its segment and its default route points at that
// segment's NAT VM. The host does not reach VM addresses, so Lima forwards the Hub's port.
import { appendFileSync, readFileSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { REPO, deployment, run, sh } from "./deploy";
import { NODES, SEGMENTS, natFor, type Node } from "./topology";

const LIMA = process.env.LIMA_HOME ?? `${homedir()}/.lima`;
const TEMPLATE = "atellar-template";
const P = "atl-e2e-"; // name prefix of every VM
const DIR = `${REPO}/.e2e/lima`;
const ADDRS = `${DIR}/nodes.json`;
const HUB_PORT = 7450; // on this machine; 7440 is the Docker topology's

// The /24 of each Lima network, named atl-<key>.
const NETS: Record<string, string> = { public: "192.168.110", "seg-a": "192.168.111", "seg-b": "192.168.112" };
if (Object.keys(NETS).slice(1).join() !== Object.keys(SEGMENTS).join()) throw new Error("lima segments differ from topology.ts");

const vm = (n: Node) => P + n.name;
const netsOf = (n: Node) => [...(n.public ? ["public"] : []), ...(n.segment ? [n.segment] : [])];
const limactl = (...args: string[]) => sh(["limactl", "--tty=false", ...args]);

// Every node's address on each of its networks, read from the VMs by up (DHCP assigns them).
let addrs: Record<string, Record<string, string>> | undefined;
const addr = (node: string, net: string) => (addrs ??= JSON.parse(readFileSync(ADDRS, "utf8")))![node][net];

const d = deployment("lima", (node) => addr(node, "public"), () => `127.0.0.1:${HUB_PORT}`);
export const { exec, cli, nat, nodeIP } = d;

// networks adds the topology's networks to Lima's network file, where "networks" is the last key.
function networks() {
  const file = `${LIMA}/_config/networks.yaml`;
  const have = readFileSync(file, "utf8");
  for (const [name, net] of Object.entries(NETS)) {
    if (!have.includes(`\n  atl-${name}:`)) appendFileSync(file, `  atl-${name}:\n    mode: user-v2\n    gateway: ${net}.1\n    netmask: 255.255.255.0\n`);
  }
}

// template builds the VM every node is cloned from (lima/template.sh), once. Its size is set at
// creation: Lima cannot shrink a disk later.
async function template() {
  if ((await limactl("list", "--format", "{{.Name}}")).out.split("\n").includes(TEMPLATE)) return;
  const arch = process.arch === "arm64" ? "arm64" : "amd64";
  const [release] = (await (await fetch("https://go.dev/dl/?mode=json")).json()) as { files: { filename: string; os: string; arch: string; kind: string; sha256: string }[] }[];
  const go = release.files.find((f) => f.os === "linux" && f.arch === arch && f.kind === "archive")!;
  await limactl("create", "--name", TEMPLATE, "--cpus", "1", "--memory", "0.5", "--disk", "4", "--mount-none",
    "--set", ".containerd.system=false | .containerd.user=false", "template:alpine");
  await limactl("start", TEMPLATE);
  await sh(["limactl", "shell", TEMPLATE, "sudo", "sh", "-s", "--", go.filename, go.sha256], { stdin: Bun.file(`${import.meta.dir}/lima/template.sh`) });
  await limactl("stop", TEMPLATE);
  console.log(`built ${TEMPLATE}`);
}

// up creates and starts the missing VMs, then readies every node for its role. It is idempotent:
// run it again after a restart. The addresses may change then, so redeploy from control-plane.
async function up() {
  networks();
  await template();
  const status = Object.fromEntries((await limactl("list", "--format", "{{.Name}} {{.Status}}")).out.split("\n").map((l) => l.split(" ")));
  for (const n of NODES.filter((n) => !status[vm(n)])) {
    // Only the Hub's port is forwarded to this machine; the Control plane needs more than the
    // template's 512 MiB.
    const forwards = [...(n.role === "system" ? [{ guestPort: 7440, hostPort: HUB_PORT }] : []), { guestPortRange: [1, 65535], ignore: true }];
    await limactl("clone", ...netsOf(n).flatMap((net) => ["--network", `lima:atl-${net}`]), ...(n.role === "system" ? ["--memory", "1"] : []),
      "--set", `.portForwards = ${JSON.stringify(forwards)}`, TEMPLATE, vm(n));
  }
  // The first VM on a network starts that network's daemon, and a VM that starts meanwhile fails
  // to connect. The NATs are on every network between them, so they start first, one by one.
  const stopped = NODES.filter((n) => status[vm(n)] !== "Running");
  for (const n of stopped.filter((n) => n.role === "nat")) await limactl("start", vm(n));
  await Promise.all(stopped.filter((n) => n.role !== "nat").map((n) => limactl("start", vm(n))));
  // Lima writes one SSH config per VM (the port changes with every start); deploy.ts wants one
  // file with a host per node name.
  writeFileSync(`${DIR}/ssh_config`, NODES.map((n) => readFileSync(`${LIMA}/${vm(n)}/ssh.config`, "utf8").replace(/^Host .*/m, `Host ${n.name}`)).join("\n"));

  addrs = Object.fromEntries(await Promise.all(NODES.map(async (n) => {
    const { out } = await exec(n.name, "ip -4 -o addr show");
    return [n.name, Object.fromEntries(netsOf(n).map((net) => [net, out.match(new RegExp(`inet (${NETS[net]}\\.\\d+)/`))![1]]))];
  })));
  writeFileSync(ADDRS, JSON.stringify(addrs, null, 2));

  await Promise.all(NODES.map(async (n) => {
    if (!n.public) {
      const r = await exec(n.name, `ip route replace default via ${addr(natFor(n)!.name, n.segment!)}`);
      if (r.code) throw new Error(`${n.name}: ${r.err}`);
    }
    // Only a NAT uses the range: the segment it serves.
    await d.prepare(n, `${NETS[n.segment ?? "public"]}.0/24`);
    console.log(`${n.name}: up ${JSON.stringify(addrs![n.name])}`);
  }));
}

// down deletes the topology's VMs; the template and the networks stay.
async function down() {
  const vms = (await limactl("list", "--format", "{{.Name}}")).out.split("\n").filter((v) => v.startsWith(P));
  if (vms.length) await limactl("delete", "--force", ...vms);
  console.log(`deleted ${vms.length} VMs`);
}

// A deployment is up (once per boot), build, ship, control-plane, join.
if (import.meta.main) await run("lima.ts", { up, ...d.steps, down });
