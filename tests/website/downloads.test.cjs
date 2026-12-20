// Run with node --test tests/website/downloads.test.cjs. No network or browser required.
const { test } = require("node:test");
const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const { join } = require("node:path");
const { runInNewContext } = require("node:vm");

const read = file => readFileSync(join(__dirname, "../../website", file), "utf8");
const html = read("downloads.html");
const js = read("downloads.js");
const releases = "https://github.com/arellak/Wisp/releases/";
const name = "Wisp-0.4.2-x64.msi";
const url = releases + "download/v0.4.2/" + name;
const asset = name => ({ name, state: "uploaded", size: 42 });
const latest = {
  draft: false, prerelease: false, tag_name: "v0.4.2",
  assets: [asset(name), asset(name + ".sha256")],
};

function page() {
  const elements = {};
  const downloads = [];
  let signal, reply, focused;
  const timers = new Map();
  function element(id) {
    if (elements[id]) return elements[id];
    const attributes = html.match(new RegExp('<[^>]+ id="' + id + '"[^>]*>'))?.[0] ?? "";
    return elements[id] = Object.assign(new EventTarget(), {
      hidden: attributes.includes(" hidden"),
      href: attributes.match(/href="([^"]+)"/)?.[1],
      focus() { focused = id; },
      click() {
        this.dispatchEvent(new Event("click"));
        if (this.href) downloads.push(this.href);
      },
    });
  }
  const schedule = (callback, ms) => {
    timers.set(callback, ms);
    return callback;
  };
  const clear = callback => timers.delete(callback);
  const window = new EventTarget();
  runInNewContext(js, {
    document: { getElementById: element }, window, AbortController,
    setTimeout: schedule, setInterval: schedule, clearTimeout: clear, clearInterval: clear,
    fetch: (endpoint, options) => {
      assert.equal(endpoint, "https://api.github.com/repos/arellak/Wisp/releases/latest");
      assert.equal(options.credentials, "omit");
      signal = options.signal;
      return new Promise(resolve => { reply = resolve; });
    },
  });
  return {
    downloads, element, focused: () => focused,
    async respond(data = latest, status = 200) {
      reply({ ok: status === 200, status, json: async () => data });
      await new Promise(resolve => setImmediate(resolve));
    },
    tick(seconds) {
      for (let second = 1; second <= seconds; second++) {
        for (const [callback, ms] of timers) if ((second * 1000) % ms === 0) callback();
      }
    },
    leave() { window.dispatchEvent(new Event("pagehide")); },
    aborted() { return signal.aborted; },
  };
}

test("the warning and a matching manual download set work without scripts", () => {
  const warning = html.match(/<p id="release-warning"[^>]*>[\s\S]*?<\/p>/)?.[0];
  assert.ok(warning && !warning.includes("hidden") && /unstable|not stable/i.test(warning));
  assert.ok(html.indexOf(warning) < html.indexOf('id="installer"'));
  const { element } = page();
  const link = element("installer").href;
  assert.ok(link.startsWith(releases + "download/"));
  const v = link.match(/\/v(\d+\.\d+\.\d+)\/Wisp-\1-x64\.msi$/)?.[1];
  assert.ok(v);
  assert.equal(element("retry").href, link);
  assert.equal(element("checksum").href, link + ".sha256");
  assert.equal(element("release").href, releases + "tag/v" + v);
});

test("use the checked tag and pair for one request at 3 s, then allow retries", async () => {
  const p = page();
  await p.respond({ ...latest, assets: [asset("Wisp-0.3.8-x64.msi"), ...latest.assets] });
  assert.equal(p.element("installer").href, url);
  assert.equal(p.element("checksum").href, url + ".sha256");
  assert.equal(p.element("release").href, releases + "tag/v0.4.2");
  p.tick(2);
  assert.deepEqual(p.downloads, []);
  p.tick(1);
  assert.deepEqual(p.downloads, [url]);
  p.tick(5);
  assert.deepEqual(p.downloads, [url]);
  p.element("retry").click();
  assert.deepEqual(p.downloads, [url, url]);
});

test("reject incomplete, mismatched and unpublished releases", async () => {
  for (const invalid of [
    { draft: true }, { prerelease: true }, { tag_name: "v0.4.3" },
    { tag_name: "v0.4.2/../other" }, { tag_name: ["v0.4.2"] },
    { assets: [] }, { assets: [asset(name)] },
    { assets: [asset(name), asset("Wisp-0.4.3-x64.msi.sha256")] },
    { assets: [asset(name), { ...latest.assets[1], state: "starter" }] },
    { assets: [{ ...asset(name), size: 0 }, latest.assets[1]] },
    { assets: [asset(name), { ...latest.assets[1], size: 0 }] },
    { assets: latest.assets.map(a => asset(a.name.replace("x64", "arm64"))) },
    { status: 404 }, { status: 429 },
  ]) {
    const p = page();
    const fallback = p.element("installer").href;
    await p.respond({ ...latest, ...invalid }, invalid.status);
    p.tick(10);
    assert.deepEqual(p.downloads, [], JSON.stringify(invalid));
    assert.equal(p.element("installer").href, fallback);
  }
});

test("manual clicks, cancellation and navigation suppress automatic downloads", async () => {
  for (const action of ["cancel", "installer", "retry", "leave"]) {
    const p = page();
    await p.respond();
    p.tick(1);
    if (action === "leave") p.leave();
    else p.element(action).click();
    p.tick(5);
    assert.deepEqual(p.downloads, ["installer", "retry"].includes(action) ? [url] : []);
    if (action === "cancel") assert.equal(p.focused(), "installer");
  }
});

test("a late API response cannot restart a download after manual use, timeout or pagehide", async () => {
  for (const action of ["installer", "leave", "timeout"]) {
    const p = page();
    if (action === "installer") p.element("installer").click();
    if (action === "leave") p.leave();
    if (action === "timeout") p.tick(8);
    assert.equal(p.aborted(), true, action);
    const before = [...p.downloads];
    await p.respond();
    p.tick(5);
    assert.deepEqual(p.downloads, before);
  }
});
