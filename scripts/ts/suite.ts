// The end-to-end checks, run against a topology through its access functions (tools/ts/local.ts,
// tools/ts/lima.ts, tools/ts/aws.ts). Containers are pinned to workers by a node label, so every kind of path (same
// node, same segment, direct WireGuard, hole punched, relayed, other cluster) carries real traffic.
import { beforeAll, describe, expect, test } from "bun:test";
import { NODES } from "../../tools/ts/topology";

export interface Topology {
  // exec runs a shell command as root on a node.
  exec(node: string, cmd: string): Promise<{ code: number; out: string; err: string }>;
  // cli runs the operator CLI against the topology's Hub.
  cli(...args: string[]): Promise<string>;
  // nat switches a NAT between cone (hole punching works) and symmetric (pairs need a relay).
  nat(name: string, mode: "cone" | "symmetric"): Promise<void>;
  // nodeIP is a node's public address.
  nodeIP(name: string): string;
}

const WORKERS = NODES.filter((n) => n.role === "worker");

export function suite(name: string, { exec, cli, nat, nodeIP }: Topology) {
  const NS = "e2e";
  const PRIVATE = "e2e-private";
  const json = async (...args: string[]) => {
    const out = (await cli("-o", "json", ...args)).trim();
    return out ? JSON.parse(`[${out.replace(/\}\n\{/g, "},{")}]`) : [];
  };

  async function until<T>(what: string, get: () => Promise<T | undefined>, seconds = 180): Promise<T> {
    for (const end = Date.now() + seconds * 1000; Date.now() < end; await Bun.sleep(2000)) {
      const v = await get().catch(() => undefined);
      if (v !== undefined) return v;
    }
    throw new Error(`timed out waiting for ${what}`);
  }

  // web is the name of the test server container on a worker.
  const web = (node: string) => `web-${node}`;

  // fetch runs wget inside a container on its node.
  async function fetch(ns: string, from: string, url: string) {
    const node = from.replace(/^web-/, "");
    const id = `${ns}_${from}`;
    return exec(node, `ctr -n atellar tasks exec --exec-id t${Date.now()}${Math.floor(Math.random() * 1e6)} ${id} wget -qO- -T 5 ${url}`);
  }

  async function runWeb(ns: string, node: string, cluster: string) {
    await create("containers", "create", web(node), "-n", ns, "--image", "busybox:1.37", "--label", "app=web",
      "--cluster-selector", `name=${cluster}`, "--node-selector", `e2e/node=${node}`,
      "--command", "sh", "--args=-c", "--args=mkdir -p /www; hostname > /www/index.html; exec httpd -f -p 8080 -h /www");
  }

  const ips: Record<string, string> = {};

  // create runs a create command; an object left from an earlier run is fine.
  async function create(...args: string[]) {
    await cli(...args).catch((e) => {
      if (!String(e).includes("already_exists")) throw e;
    });
  }

  beforeAll(async () => {
    for (const n of WORKERS) await cli("nodes", "label", n.name, `e2e/node=${n.name}`);
    await create("namespaces", "create", NS);
    await create("namespaces", "create", PRIVATE, "--type", "private", "--cidr", "10.200.0.0/16,fd00:200::/48", "--service-cidr", "10.201.0.0/16,fd00:201::/108");
    for (const n of WORKERS) await runWeb(NS, n.name, n.cluster!);
    await runWeb(PRIVATE, "c1-w1", "c1");
    for (const n of WORKERS) {
      ips[n.name] = await until(`${web(n.name)} running`, async () => {
        const [c] = await json("containers", "get", web(n.name), "-n", NS);
        return c?.status?.phase === "CONTAINER_PHASE_RUNNING" ? c.status.ipv4 : undefined;
      }, 300);
    }
  }, 400_000);

  describe(name, () => {
    test("every node is ready", async () => {
      const nodes = await json("nodes", "list");
      expect(nodes.map((n: any) => n.meta.name).sort()).toEqual(WORKERS.map((n) => n.name).sort());
      for (const n of nodes) expect(n.status.state).toBe("NODE_STATE_READY");
    });

    test("containers reach each other across every path", async () => {
      // Pairs behind two NATs may still be hole punching; after its timeout
      // (30s) the Manager falls back to a relay, so failing pairs are retried.
      let pending = WORKERS.flatMap((a) => WORKERS.map((b) => [a.name, b.name]));
      let failures: string[] = [];
      for (const end = Date.now() + 90_000; pending.length && Date.now() < end; await Bun.sleep(5000)) {
        failures = [];
        const results = await Promise.all(pending.map(async ([a, b]) => {
          const r = await fetch(NS, web(a), `http://${ips[b]}:8080/`);
          const ok = r.code === 0 && r.out === web(b);
          if (!ok) failures.push(`${a} -> ${b}: ${r.out}${r.err}`);
          return ok;
        }));
        pending = pending.filter((_, i) => !results[i]);
      }
      expect(failures).toEqual([]);
    }, 150_000);

    test("a Service name balances over its backends", async () => {
      await create("services", "create", "web", "-n", NS, "--selector", "app=web", "--port", "80:8080");
      const seen = new Set<string>();
      await until("service answers", async () => {
        const r = await fetch(NS, web("c3-w2"), "http://web/");
        if (r.code === 0 && r.out.startsWith("web-")) seen.add(r.out);
        return seen.size >= 2 ? true : undefined;
      }, 120);
    }, 150_000);

    test("container names resolve", async () => {
      const r = await fetch(NS, web("c1-w2"), `http://${web("c2-w1")}:8080/`);
      expect(r.out).toBe(web("c2-w1"));
    });

    test("a Private namespace is isolated", async () => {
      await until("private container running", async () => {
        const [c] = await json("containers", "get", web("c1-w1"), "-n", PRIVATE);
        return c?.status?.phase === "CONTAINER_PHASE_RUNNING" ? true : undefined;
      });
      const r = await fetch(PRIVATE, web("c1-w1"), `http://${ips["c2-w1"]}:8080/`);
      expect(r.code).not.toBe(0);
    }, 200_000);

    test("containers reach the internet", async () => {
      const r = await fetch(NS, web("c2-w2"), "http://example.com/");
      expect(r.code).toBe(0);
    });

    // The ingress nodes are c1-w1 and c2-w1; clients are on the public network (nat-a).
    test("an HTTP Ingress serves HTTPS with an ACME certificate on every ingress node", async () => {
      await create("ingresses", "create", "web", "-n", NS, "--host", "web.e2e.test", "--service", "web", "--service-port", "80");
      await until("certificate", async () => {
        const [i] = await json("ingresses", "get", "web", "-n", NS);
        return i?.status?.certificateReady ? true : undefined;
      }, 120);
      for (const node of ["c1-w1", "c2-w1"]) {
        const r = await until(`https on ${node}`, async () => {
          const r = await exec("nat-a", `curl -sk --max-time 5 --resolve web.e2e.test:443:${nodeIP(node)} https://web.e2e.test/`);
          return r.code === 0 && r.out.startsWith("web-") ? r : undefined;
        }, 60);
        expect(r.out).toStartWith("web-");
        const redirect = await exec("nat-a", `curl -s -o /dev/null -w '%{http_code}' --max-time 5 -H 'Host: web.e2e.test' http://${nodeIP(node)}/`);
        expect(redirect.out).toBe("308");
      }
    }, 200_000);

    test("a TCP Ingress forwards a public port", async () => {
      await create("ingresses", "create", "web-tcp", "-n", NS, "--protocol", "tcp", "--port", "9000", "--service", "web", "--service-port", "80");
      const r = await until("tcp ingress", async () => {
        const r = await exec("nat-a", `curl -s --max-time 5 http://${nodeIP("c1-w1")}:9000/`);
        return r.code === 0 && r.out.startsWith("web-") ? r : undefined;
      }, 60);
      expect(r.out).toStartWith("web-");
    }, 90_000);

    // c1-w2 and c2-w2 sit behind different NATs in different clusters.
    const pair = "c1-w2--c2-w2";
    const pathOf = async () => (await json("paths", "list")).find((p: any) => p.meta.name === pair);

    test("a pair behind two cone NATs hole punches", async () => {
      await until("punched path", async () => {
        const p = await pathOf();
        return p?.type === "PATH_TYPE_WIREGUARD_DIRECT" && p.up ? true : undefined;
      }, 120);
      expect((await fetch(NS, web("c1-w2"), `http://${ips["c2-w2"]}:8080/`)).out).toBe(web("c2-w2"));
    }, 150_000);

    test("a symmetric NAT falls back to a relay", async () => {
      await nat("nat-b", "symmetric");
      try {
        await until("relayed path", async () => {
          const p = await pathOf();
          return p?.type === "PATH_TYPE_WIREGUARD_RELAY" && p.up ? true : undefined;
        }, 120);
        await until("traffic over the relay", async () => {
          const r = await fetch(NS, web("c1-w2"), `http://${ips["c2-w2"]}:8080/`);
          return r.out === web("c2-w2") ? true : undefined;
        }, 60);
      } finally {
        await nat("nat-b", "cone");
      }
    }, 200_000);
  });
}
