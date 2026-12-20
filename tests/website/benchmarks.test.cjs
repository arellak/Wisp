// Check the public charts against their underlying run windows. No browser or WSL needed.
const { test } = require("node:test");
const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const { resolve } = require("node:path");

const read = file => readFileSync(resolve(__dirname, "../..", file), "utf8");
const dir = "docs/benchmarks/2026-12-20";
const [head, ...lines] = read(dir + "/docker-desktop.csv").trim().split(/\r?\n/);
const keys = head.split(",");
const rows = lines.map(line => {
  const values = line.split(",");
  assert.equal(values.length, keys.length);
  return Object.fromEntries(keys.map((key, i) => [key, values[i]]));
});
const products = ["Wisp", "Docker Desktop"];
const memory = read("website/benchmark-v0.3.1-memory.svg");
const build = read("website/benchmark-v0.3.1-build.svg");
const median = values => [...values].sort((a, b) => a - b)[1];
const format = value => value.toLocaleString("en-US", { minimumFractionDigits: 1, maximumFractionDigits: 1 });
function samples(product, scenario, key) {
  const set = rows.filter(r => r.product === product && r.scenario === scenario);
  assert.deepEqual(set.map(r => +r.trial), [1, 2, 3]);
  const values = set.map(r => Number(r[key]));
  assert.ok(values.every(n => Number.isFinite(n) && n > 0));
  return values;
}

test("Windows memory bars use both running engines and exclude guest memory", () => {
  const stages = ["running_idle", "compose", "build", "build_idle"];
  const widths = [...memory.matchAll(/<rect x="360" [^>]+width="([\d.]+)"/g)].map(m => +m[1]);
  assert.equal(widths.length, 8);
  for (const stage of stages) {
    const values = products.map(product => median(samples(product, stage, "host_private_mib")));
    for (const value of values) {
      assert.ok(memory.includes(format(value) + " MiB"));
      assert.ok(Math.abs(widths.shift() - value * 840 / 300) < 0.006);
    }
    const change = 100 * (values[0] / values[1] - 1);
    assert.ok(memory.includes(format(Math.abs(change)) + (change < 0 ? "% less" : "% more")));
  }
  const stopped = median(samples("Wisp", "engine_stopped", "host_private_mib"));
  assert.ok(memory.includes(format(stopped) + " MiB"));
  assert.ok(memory.includes("Excludes the WSL virtual machine"));
});

test("the separate Linux readings cover Wisp and come from the same windows", () => {
  const report = read(dir + "/docker-desktop.md").split("### Wisp memory inside WSL")[1].split("## Build time")[0];
  const guest = ["running_idle", "compose", "build", "build_idle"].map(stage =>
    format(median(samples("Wisp", stage, "engine_mib"))));
  assert.deepEqual([...report.matchAll(/\| ([\d,.]+) \|$/gm)].map(m => m[1]), guest);
  assert.ok(rows.filter(r => r.product === "Docker Desktop").every(r => r.engine_mib === ""));
  for (const file of ["README.md", "website/index.html", "website/benchmarks.html"]) {
    assert.ok(read(file).includes(guest[1] + " MiB"), file);
  }
});

test("image build chart shows all elapsed times and a common linear scale", () => {
  const groups = products.map(product => samples(product, "build", "build_seconds"));
  const widths = [...build.matchAll(/<rect x="362" [^>]+width="([\d.]+)"/g)].map(m => +m[1]);
  assert.equal(widths.length, 2);
  for (const group of groups) {
    for (const value of group) assert.ok(build.includes(format(value) + " s"));
    assert.ok(build.includes(format(median(group)) + " s"));
  }
  assert.ok(Math.abs(widths[0] / widths[1] - median(groups[0]) / median(groups[1])) < 0.0001);
});

test("both charts identify the products and distinct measurement dates", () => {
  assert.equal(rows.length, 27);
  for (const [product, version, date, label] of [
    ["Wisp", "0.3.1", "2026-12-20", "20 Dec 2026"],
    ["Docker Desktop", "4.26.1", "2026-12-12", "12 Dec 2026"],
  ]) {
    assert.ok(rows.filter(r => r.product === product).every(r => r.version === version && r.measured_on === date));
    for (const chart of [memory, build]) {
      assert.ok(chart.includes(product + " " + version));
      assert.ok(chart.includes(label));
    }
  }
});

test("the offline selector uses the same individual trials as the CSV", () => {
  const match = read(dir + "/index.html").match(/const compared=([^\n]+);/);
  assert.ok(match);
  const compared = JSON.parse(match[1]);
  const groups = ["Docker Desktop", "Wisp"];
  const host = ["running_idle", "compose", "build", "build_idle"].map(stage =>
    groups.map(product => samples(product, stage, "host_private_mib")));
  assert.deepEqual(compared.memory, host);
  assert.deepEqual(compared.build, [groups.map(product => samples(product, "build", "build_seconds"))]);
});


test("compact homepage charts keep the same units, medians and trial order", () => {
  const page = read("website/index.html");
  const pair = (stage, key) => products.map(product => samples(product, stage, key));
  const memoryValues = ["running_idle", "compose", "build", "build_idle"].flatMap(stage =>
    pair(stage, "host_private_mib").map(median));
  const groups = pair("build", "build_seconds");
  const times = [...groups.map(median), ...[0, 1, 2].flatMap(i => groups.map(group => group[i]))];
  for (const [panel, numbers, unit, maximum] of [
    ["host-panel", memoryValues, "MiB", 300],
    ["build-panel", times, "s", 120],
  ]) {
    const table = page.split('id="' + panel + '">')[1].split("</table>")[0];
    const cells = [...table.matchAll(/<td>([\d.]+) (MiB|s)<svg [^>]+viewBox="0 0 (\d+) 5"[^>]*><rect width="([\d.]+)"/g)];
    assert.equal(cells.length, numbers.length);
    for (const [i, [, value, label, scale, width]] of cells.entries()) {
      assert.equal(value, format(numbers[i]));
      assert.equal(label, unit);
      assert.equal(Number(scale), maximum);
      assert.ok(Math.abs(Number(width) - numbers[i]) <= 0.00051);
    }
  }
});
