import { describe, expect, test } from "bun:test";
import topology from "../topology.json";
import { NODES, natFor } from "./topology";

const workers = NODES.filter((n) => n.role === "worker");
const natted = workers.filter((n) => !n.public);
const clusters = [...new Set(workers.map((n) => n.cluster!))];

// The topology rules from CLAUDE.md ("Tests") and plan.md ("Discovery").
const rules: [string, () => boolean][] = [
  ["3 clusters x 2 workers", () => clusters.length === 3 && clusters.every((c) => workers.filter((n) => n.cluster === c).length === 2)],
  ["one cluster's workers on two segments", () => clusters.some((c) => new Set(workers.filter((n) => n.cluster === c && n.segment).map((n) => n.segment)).size === 2)],
  ["one segment shared by two clusters", () => workers.some((a) => workers.some((b) => a.segment && a.segment === b.segment && a.cluster !== b.cluster))],
  ["a worker with no private underlay", () => workers.some((n) => !n.segment)],
  ["two NATed workers in different segments", () => new Set(natted.map((n) => n.segment)).size >= 2],
  ["every NATed worker has its own NAT", () => natted.every((n) => natFor(n)) && new Set(natted.map((n) => natFor(n)!.name)).size === natted.length],
  ["one public relay per cluster", () => clusters.every((c) => workers.some((n) => n.cluster === c && n.relay && n.public))],
  ["relays are public", () => NODES.every((n) => !n.relay || n.public)],
  ["two public ingress nodes in different clusters", () => new Set(workers.filter((n) => n.ingress && n.public).map((n) => n.cluster)).size >= 2],
  ["every segment has at least two workers", () => Object.values(Object.groupBy(workers.filter((n) => n.segment), (n) => n.segment!)).every((g) => g!.length >= 2)],
  ["a NATed worker without a shared underlay has a public node in its cluster", () => natted.every((n) => workers.some((p) => p.cluster === n.cluster && p.public))],
  ["unique names", () => new Set(NODES.map((n) => n.name)).size === NODES.length],
];

describe("topology", () => {
  test.each(rules)("%s", (_, ok) => expect(ok()).toBe(true));
});

const ip = (s: string) => s.split(".").reduce((a, o) => a * 256 + Number(o), 0);
const range = (c: string) => {
  const [a, len] = c.split("/");
  const size = 2 ** (32 - Number(len));
  return [ip(a), ip(a) + size - 1, size];
};

describe("public_cidrs", () => {
  const ranges = topology.public_cidrs.map(range).sort((x, y) => x[0] - y[0]);
  test("cover everything except 10.0.0.0/8, without overlap", () => {
    expect(ranges.reduce((s, r) => s + r[2], 0)).toBe(2 ** 32 - 2 ** 24);
    ranges.slice(1).forEach((r, i) => expect(r[0]).toBeGreaterThan(ranges[i][1]));
  });
  test.each(["10.0.0.0", "10.90.1.7", "10.255.255.255"])("exclude %s", (a) => {
    expect(ranges.some(([lo, hi]) => ip(a) >= lo && ip(a) <= hi)).toBe(false);
  });
});
