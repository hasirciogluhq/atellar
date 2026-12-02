// The AWS e2e topology. OpenTofu (tools/tofu/aws) owns the AWS resources; this file sets the
// nodes up and deploys Atellar on them over SSH, one step per command, and gives the checks
// access to them. Nothing
// here creates or deletes AWS resources. README.md describes the commands.
import { randomBytes } from "node:crypto";
import { existsSync, readFileSync, writeFileSync } from "node:fs";
import { resolve } from "node:path";
import topology from "../topology.json";
import { NODES, type Node } from "./topology";

const REPO = resolve(import.meta.dir, "../..");
const DIR = `${REPO}/.e2e/aws`;
const CLI = `${DIR}/atellar`;
const IMAGE = "atellar:aws";
const SSH = ["-F", `${DIR}/ssh_config`];
const WORKERS = NODES.filter((n) => n.role === "worker");
const CLUSTERS = [...new Set(WORKERS.map((n) => n.cluster!))];

const quote = (s: string) => `'${s.replaceAll("'", `'\\''`)}'`;

async function sh(cmd: string[], opts: { stdin?: Blob; env?: Record<string, string>; check?: boolean } = {}) {
  const p = Bun.spawn(cmd, { cwd: REPO, env: { ...process.env, ...opts.env }, stdin: opts.stdin ?? "ignore", stdout: "pipe", stderr: "pipe" });
  const [out, err, code] = await Promise.all([new Response(p.stdout).text(), new Response(p.stderr).text(), p.exited]);
  if (code && opts.check !== false) throw new Error(`${cmd.slice(0, 4).join(" ")}: exit ${code}\n${out}${err}`);
  return { code, out: out.trim(), err: err.trim() };
}

// exec runs a shell command as root on a node.
export const exec = (node: string, cmd: string) => sh(["ssh", ...SSH, node, `sudo sh -c ${quote(cmd)}`], { check: false });

// script runs a local shell script as root on a node and returns its output.
const script = async (node: string, file: string, ...args: string[]) =>
  (await sh(["ssh", ...SSH, node, `$(command -v doas || echo sudo) sh -s -- ${args.map(quote).join(" ")}`], { stdin: Bun.file(`${import.meta.dir}/aws/${file}`) })).out;

export async function cli(...args: string[]) {
  return (await sh([CLI, ...args], { env: { ATELLAR_CONFIG: `${DIR}/config.json` } })).out;
}

async function until(what: string, ok: () => Promise<boolean>, minutes = 5) {
  for (const end = Date.now() + minutes * 60_000; Date.now() < end; await Bun.sleep(3000)) if (await ok()) return;
  throw new Error(`timed out waiting for ${what}`);
}

// setup installs what each node needs (aws/node.sh). The system VM and the NATs go first: NATed
// workers are reached through the one and reach the internet through the others.
async function setup() {
  const one = async (n: Node) => {
    await until(`ssh to ${n.name}`, async () => (await sh(["ssh", ...SSH, n.name, "true"], { check: false })).code === 0);
    await script(n.name, "node.sh", n.role, n.name, n.role === "worker" && n.public && n.segment ? "2" : "1", topology.vpc_cidr);
    console.log(`${n.name}: set up`);
  };
  await Promise.all(NODES.filter((n) => n.role !== "worker").map(one));
  await Promise.all(WORKERS.map(one));
}

const TAR = `${DIR}/image.tar.gz`;
const SYSTEM = NODES.find((n) => n.role === "system")!;
const STATE = `${DIR}/deploy.json`;

// The admin token and secret key (made once) and the Hub's CA hash, kept between the steps.
function state(): { admin: string; secretKey: string; caHash?: string } {
  if (!existsSync(STATE)) save({ admin: randomBytes(24).toString("hex"), secretKey: randomBytes(32).toString("base64") });
  return JSON.parse(readFileSync(STATE, "utf8"));
}
const save = (s: object) => writeFileSync(STATE, JSON.stringify(s), { mode: 0o600 });

async function must(node: string, cmd: string) {
  const r = await exec(node, cmd);
  if (r.code) throw new Error(`${node}: ${r.out}${r.err}`);
}

// build makes the operator CLI and the arm64 image from the working tree.
async function build() {
  const version = `e2e-${Date.now()}`;
  await Promise.all([
    sh(["go", "build", "-o", CLI, "./cmd/atellar"]),
    sh(["docker", "build", "-q", "--platform", "linux/arm64", "--build-arg", `VERSION=${version}`, "-t", IMAGE, "."]),
  ]);
  await sh(["sh", "-c", `docker save ${IMAGE} | gzip > ${TAR}`]);
  console.log(`built ${version}`);
}

// ship installs the build on the system VM and the workers. Only the image is uploaded, once:
// the system VM takes the node binary out of it and serves both to the workers (port 8099)
// while they install. The image goes into containerd directly, so no registry is needed.
async function ship() {
  await sh(["scp", ...SSH, TAR, `${SYSTEM.name}:/tmp/image.tar.gz`]);
  await must(SYSTEM.name, [
    "rm -rf /tmp/ship && mkdir /tmp/ship && gunzip -c /tmp/image.tar.gz > /tmp/ship/image.tar && rm /tmp/image.tar.gz",
    `docker load -q -i /tmp/ship/image.tar && id=$(docker create ${IMAGE}) && docker cp $id:/usr/local/bin/atellar /tmp/ship/atellar && docker rm $id`,
    "install -m 755 /tmp/ship/atellar /usr/local/bin/atellar",
    "docker rm -f atl-ship 2>/dev/null; docker run -d --name atl-ship --network host -v /tmp/ship:/www:ro busybox:1.37 httpd -f -p 8099 -h /www",
  ].join(" && "));
  const from = `http://${nodeIP(SYSTEM.name)}:8099`;
  await Promise.all(WORKERS.map((n) => must(n.name, [
    `curl -fsS -o /tmp/atellar ${from}/atellar && install -m 755 /tmp/atellar /usr/local/bin/atellar && rm /tmp/atellar`,
    `curl -fsS ${from}/image.tar | ctr -n atellar images import -`,
  ].join(" && "))));
  await must(SYSTEM.name, "docker rm -f atl-ship && rm -rf /tmp/ship");
  console.log("shipped");
}

// controlPlane (re)starts Postgres, Pebble, the Hub and the Managers on the system VM
// (aws/control-plane.sh) with empty state and logs this machine's CLI in.
async function controlPlane() {
  const s = state();
  const ip = nodeIP(SYSTEM.name);
  s.caHash = (await script(SYSTEM.name, "control-plane.sh", IMAGE, s.admin, s.secretKey, ip, ...CLUSTERS)).split("\n").pop()!;
  save(s);
  await cli("login", "--hub", `${ip}:7440`, "--token", s.admin, "--ca-cert-hash", s.caHash, "--name", "aws");
  console.log(`control plane up: hub ${ip}:7440`);
}

// join admits every worker into its cluster and waits until all are ready.
async function join() {
  const { caHash } = state();
  const ip = nodeIP(SYSTEM.name);
  await Promise.all(WORKERS.map(async (n) => {
    const token = (await cli("join-tokens", "create", "--cluster", n.cluster!)).match(/--token (\S+)/)![1];
    const labels = [n.relay && "atellar.io/relay=true", n.ingress && "atellar.io/ingress=true"].filter(Boolean).map((l) => ` --label ${l}`).join("");
    await must(n.name, [
      `grep -q ' pebble$' /etc/hosts || echo '${ip} pebble' >> /etc/hosts`,
      `atellar agent join --manager ${ip}:${7441 + CLUSTERS.indexOf(n.cluster!)} --token ${token} --ca-cert-hash ${caHash} --name ${n.name}${labels}`,
      "atellar agent install",
    ].join(" && "));
  }));
  await until("all nodes ready", async () => (await cli("nodes", "list")).split("\n").filter((l) => l.includes(" ready ")).length === WORKERS.length);
  console.log(await cli("nodes", "list"));
}

// nat runs the NAT instance's atellar-nat script (aws/node.sh).
export async function nat(name: string, mode: "cone" | "symmetric") {
  const r = await exec(name, `atellar-nat ${mode}`);
  if (r.code) throw new Error(`${name}: ${r.err}`);
}

// What OpenTofu knows about the nodes, read on first use: build needs no topology.
let nodes: Record<string, { public_ip: string | null }> | undefined;
export function nodeIP(name: string) {
  nodes ??= JSON.parse(Bun.spawnSync(["tofu", `-chdir=${REPO}/tools/tofu/aws`, "output", "-json", "nodes"]).stdout.toString());
  return nodes![name].public_ip!;
}

// One step per command; a deployment is setup (once per topology), build, ship, control-plane, join.
if (import.meta.main) {
  const steps: Record<string, () => Promise<void>> = { setup, build, ship, "control-plane": controlPlane, join };
  const step = steps[Bun.argv[2]];
  if (step) await step();
  else console.log(`usage: bun tools/ts/aws.ts ${Object.keys(steps).join("|")}`);
}
