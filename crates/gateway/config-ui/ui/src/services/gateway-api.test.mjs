// Pins the refusal threading every route shares: a refusal from a
// route other than config-apply throws a GatewayHttpError that includes the
// envelope's `error.code` alongside its message, so callers can branch
// on the code (the way the desk words the apply_cancelled toast).
import assert from "node:assert/strict";
import test from "node:test";

import { jsonResponse, loadApp } from "../test-support.mjs";

/** A minimal Storage stand-in holding one verified key. */
function storageShim() {
  const map = new Map([["gateway-api-key", "k"]]);
  return {
    getItem: (key) => (map.has(key) ? map.get(key) : null),
    setItem: (key, value) => map.set(key, String(value)),
    removeItem: (key) => map.delete(key),
  };
}

test("a putConfig refusal includes the envelope's error code", async () => {
  const app = await loadApp();
  const fetchFn = async () =>
    jsonResponse(
      {
        error: {
          message: "unknown field `typo`",
          type: "invalid_request_error",
          code: "config_invalid",
        },
      },
      422,
    );
  const api = new app.GatewayApi({ fetchFn, storage: storageShim() });

  await assert.rejects(api.putConfig({}), (error) => {
    assert.ok(error instanceof app.GatewayHttpError, "the refusal throws GatewayHttpError");
    assert.equal(error.status, 422);
    assert.equal(error.message, "unknown field `typo`", "the envelope message is kept");
    assert.equal(error.code, "config_invalid", "the error includes the envelope code");
    return true;
  });
});

test("status reads supervision and a rolled-back restart", async () => {
  const app = await loadApp();
  const failure = { at: "2026-12-03T00:00:00Z", exit: 1, log_tail: "error: boot failed" };
  const fetchFn = async () =>
    jsonResponse({ config_generation: "g", supervised: true, restart_failure: failure });
  const api = new app.GatewayApi({ fetchFn, storage: storageShim() });

  const status = await api.getStatus();

  assert.equal(status.supervised, true);
  assert.deepEqual(status.restart_failure, failure);
});

test("status without restart facts reads as unsupervised with no failure", async () => {
  const app = await loadApp();
  const fetchFn = async () =>
    jsonResponse({ config_generation: "g", restart_failure: { exit: "not a record" } });
  const api = new app.GatewayApi({ fetchFn, storage: storageShim() });

  const status = await api.getStatus();

  assert.equal(status.supervised, false, "a gateway that does not say is unsupervised");
  assert.equal(status.restart_failure, null, "a malformed record raises no banner");
});

test("the dirty report reads whether applying takes a restart", async () => {
  const app = await loadApp();
  const fetchFn = async () =>
    jsonResponse({
      dirty: true,
      pending_files: ["gateway.env"],
      changed_sections: [],
      restart_required: true,
    });
  const api = new app.GatewayApi({ fetchFn, storage: storageShim() });

  assert.equal((await api.getConfigDirty()).restart_required, true);
});

test("restart posts the restart route, and an unsupervised refusal keeps its code", async () => {
  const app = await loadApp();
  const calls = [];
  let supervised = true;
  const fetchFn = async (url, init) => {
    calls.push({ url: String(url), method: init?.method });
    return supervised
      ? new Response(null, { status: 202 })
      : jsonResponse(
          {
            error: {
              message: "the gateway is not running under a supervisor",
              type: "invalid_request_error",
              code: "restart_unavailable",
            },
          },
          409,
        );
  };
  const api = new app.GatewayApi({ fetchFn, storage: storageShim() });

  await api.restart();
  assert.ok(calls[0].url.endsWith("/admin/restart"));
  assert.equal(calls[0].method, "POST");

  supervised = false;
  await assert.rejects(api.restart(), (error) => {
    assert.ok(error instanceof app.GatewayHttpError);
    assert.equal(error.status, 409);
    assert.equal(error.code, "restart_unavailable");
    return true;
  });
});

test("with no stored key, requests present no Authorization header", async () => {
  const app = await loadApp();
  const headers = [];
  const fetchFn = async (_url, init) => {
    headers.push(new Headers(init?.headers).get("Authorization"));
    return jsonResponse({ config_generation: "g" });
  };
  const storage = storageShim();
  storage.removeItem("gateway-api-key");
  const api = new app.GatewayApi({ fetchFn, storage });

  await api.getStatus();
  storage.setItem("gateway-api-key", "k");
  await api.getStatus();

  // A blank bearer would cost the page the gateway's loopback trust once
  // its `/auth` cookie stops verifying, as it does after a restart.
  assert.deepEqual(headers, [null, "Bearer k"]);
});
