import assert from "node:assert/strict";
import test from "node:test";
import { FakeDocument, FakeStorage, ids, libraryOf, testCapabilities } from "./dom-fakes.mjs";

const unpairedStatus = {
  supported: true,
  paired: false,
  state: "unpaired",
  lastSuccessAt: null,
  lastSuccessRevision: null,
  dirty: false,
  lastErrorCategory: null,
  thisDeviceId: null,
  devices: [],
  groupState: null,
  membershipState: null,
  masterMemberId: null,
  thisMemberId: null,
  credentialVersion: null,
  keyEpoch: null,
  controlVerifiedAt: null,
  codeReady: false,
};
const flush = () => new Promise((resolve) => setImmediate(resolve));

test("a failed startup load says so and Try again re-runs the load", async (t) => {
  const document = new FakeDocument(ids);
  const localStorage = new FakeStorage();
  const window = new EventTarget();
  const globalNames = ["document", "localStorage", "performance", "sessionStorage", "window"];
  const originalGlobals = new Map(globalNames.map((name) => [name, Object.getOwnPropertyDescriptor(globalThis, name)]));
  window.setTimeout = () => 0;
  localStorage.setItem("random-frame-risk-accepted", "accepted");
  Object.assign(globalThis, {
    document,
    localStorage,
    performance: { getEntriesByType: () => [{ type: "back_forward" }] },
    sessionStorage: new FakeStorage(),
    window,
  });
  const originalError = console.error;
  console.error = () => {
    // The unknown-error path logs; keep test output quiet.
  };
  let failing = true;
  const invocations = [];
  window.__TAURI_INTERNALS__ = {
    async invoke(command) {
      if (command === "get_platform_capabilities") return testCapabilities;
      if (command === "get_user_preferences" || command === "set_user_preferences")
        return { theme: null, historyPageSize: null };
      invocations.push(command);
      if (command === "get_history") {
        if (failing) throw { kind: "persistence" };
        return { history: [], index: -1 };
      }
      if (command === "get_saved_library") return libraryOf();
      if (command === "startup_sync") return unpairedStatus;
      if (command === "get_sync_status") return unpairedStatus;
      return null;
    },
  };
  t.after(() => {
    console.error = originalError;
    for (const [name, descriptor] of originalGlobals) {
      if (descriptor) Object.defineProperty(globalThis, name, descriptor);
      else delete globalThis[name];
    }
  });

  await import(`../dist/test-client/app.js?test=${Date.now()}`);
  await flush();
  const get = (id) => document.querySelector(`#${id}`);
  assert.equal(get("error-state").hidden, false);
  assert.equal(get("error-title").textContent, "Your history couldn’t be loaded.");
  assert.doesNotMatch(get("error-message").textContent, /source|Prnt\.sc/);
  assert.equal(get("retry-button").textContent, "Try again");

  assert.equal(get("draw-button").getAttribute("aria-disabled"), "true");
  get("draw-button").click();
  await flush();
  assert.equal(invocations.includes("get_random_frame"), false);

  failing = false;
  get("retry-button").click();
  await flush();
  await flush();
  assert.equal(get("error-state").hidden, true);
  assert.equal(get("empty-state").hidden, false);
  assert.equal(get("draw-button").getAttribute("aria-disabled"), "false");
  assert.equal(get("draw-button").getAttribute("data-invite"), "");
  assert.equal(invocations.filter((command) => command === "startup_sync").length, 1);
});

test("startup reports a damaged store once and stays quiet when there is no notice", async (t) => {
  const document = new FakeDocument(ids);
  const localStorage = new FakeStorage();
  const window = new EventTarget();
  const timers = [];
  window.setTimeout = (callback, delay) => {
    timers.push({ callback, delay });
    return timers.length;
  };
  localStorage.setItem("random-frame-risk-accepted", "accepted");
  const globalNames = ["document", "localStorage", "performance", "sessionStorage", "window"];
  const originalGlobals = new Map(globalNames.map((name) => [name, Object.getOwnPropertyDescriptor(globalThis, name)]));
  Object.assign(globalThis, {
    document,
    localStorage,
    performance: { getEntriesByType: () => [{ type: "back_forward" }] },
    sessionStorage: new FakeStorage(),
    window,
  });
  let notice = { file: "activity-v2.json" };
  const invocations = [];
  window.__TAURI_INTERNALS__ = {
    async invoke(command) {
      invocations.push(command);
      if (command === "get_platform_capabilities") return testCapabilities;
      if (command === "get_user_preferences" || command === "set_user_preferences")
        return { theme: null, historyPageSize: null };
      if (command === "take_storage_notice") return notice;
      if (command === "get_history") return { history: [], index: -1 };
      if (command === "get_saved_library") return libraryOf();
      if (command === "startup_sync" || command === "get_sync_status") return unpairedStatus;
      if (command === "list_thumbnail_cache") return [];
      return null;
    },
  };
  t.after(() => {
    for (const [name, descriptor] of originalGlobals) {
      if (descriptor) Object.defineProperty(globalThis, name, descriptor);
      else delete globalThis[name];
    }
  });
  const text = (node) => [node.textContent, ...node.children.flatMap(text)].join(" ");
  const notices = () => document.body.children.map(text).join(" ");

  await import(`../dist/test-client/app.js?notice=${Date.now()}`);
  await flush();
  await flush();
  assert.match(notices(), /Saved data was damaged/);
  assert.match(notices(), /activity-v2\.json/);
  assert.equal(invocations.filter((command) => command === "take_storage_notice").length, 1);

  // Dismiss the notice, then a launch with no notice must stay quiet.
  for (const { callback } of timers.filter(({ delay }) => delay === 6000)) callback();
  for (const { callback } of timers.filter(({ delay }) => delay === 140)) callback();
  await flush();
  assert.equal(notices().includes("Saved data was damaged"), false);
  notice = null;
  await import(`../dist/test-client/app.js?notice=${Date.now() + 1}`);
  await flush();
  await flush();
  assert.equal(notices().includes("Saved data was damaged"), false);
  assert.equal(invocations.filter((command) => command === "take_storage_notice").length, 2);
});
