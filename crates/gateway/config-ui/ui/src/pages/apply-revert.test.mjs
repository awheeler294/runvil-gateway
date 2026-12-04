// Pins the tab bar's write-path pair: shadows at load raise the
// pending-changes banner and the Apply (N) count, Apply calls the
// config-apply endpoint and clears the pair, and Revert All confirms
// before calling config-revert.
import assert from "node:assert/strict";
import test from "node:test";

import {
  bootApp,
  gatewayStub,
  jsonResponse,
  modelsFixture,
  navigate,
  settle,
} from "../test-support.mjs";

/** A stub whose pending view already differs (a previous session's save). */
function dirtyStub() {
  const config = modelsFixture();
  const pending = structuredClone(config);
  pending.local_model[1].description = "saved last session";
  // A wholly-new pending endpoint: its api_key arrives redacted, the way
  // the gateway's pending view serializes every secret.
  pending.endpoint.push({
    id: "new-ep",
    protocol: "openai",
    base_url: "https://api.example.test/v1",
    api_key: "***",
  });
  return gatewayStub({
    key: "k",
    config,
    pending,
    dirty: {
      dirty: true,
      pending_files: ["gateway.toml"],
      changed_sections: ["local_model", "endpoint"],
    },
  });
}

test("shadows at load raise the banner and Apply count, and Apply calls the endpoint", async () => {
  const stub = dirtyStub();
  const { root } = await bootApp({ key: "k", stub });

  const banner = root.querySelector(".banner-pending");
  assert.equal(banner.hidden, false, "the pending-changes banner shows at load");
  assert.match(banner.textContent, /1 pending change from a previous session/);
  assert.ok(banner.querySelector(".banner-apply"), "the banner offers Apply");
  assert.ok(banner.querySelector(".banner-revert"), "the banner offers Revert All");

  const apply = root.querySelector(".apply-button");
  assert.equal(apply.textContent, "Apply (1)", "the count comes from the dirty report");
  assert.ok(root.querySelector(".revert-button"), "Revert All renders beside Apply");

  apply.click();
  await settle();

  const call = stub.calls.find((c) => c.url.endsWith("/admin/config-apply"));
  assert.equal(call?.init.method, "POST", "Apply POSTs config-apply");
  assert.equal(root.querySelector(".apply-button"), null, "a clean report hides the pair");
  assert.equal(root.querySelector(".banner-pending").hidden, true, "the banner clears");
  assert.ok(
    root.ownerDocument.querySelector(".toast-success"),
    "the outcome surfaces as a toast",
  );
});

test("after Apply, a fresh same-session save raises the count but not the banner", async () => {
  const stub = dirtyStub();
  const { dom, root } = await bootApp({ key: "k", stub });

  root.querySelector(".apply-button").click();
  await settle();
  assert.equal(root.querySelector(".banner-pending").hidden, true, "the banner clears");

  navigate(dom, "#/local/llama-leaf");
  await settle();
  const description = root.querySelector(".field-row[data-key='description'] textarea");
  description.value = "fresh edit";
  description.dispatchEvent(new dom.window.Event("change"));
  await settle();
  root.querySelector(".detail-save").click();
  await settle();

  assert.match(
    root.querySelector(".apply-button")?.textContent ?? "",
    /Apply \(1\)/,
    "the new save raises the Apply count",
  );
  assert.equal(
    root.querySelector(".banner-pending").hidden,
    true,
    "the previous-session banner stays disarmed for same-session saves",
  );
});

test("the banner's Review opens the pending-vs-running diff table", async () => {
  const stub = dirtyStub();
  const { dom, root } = await bootApp({ key: "k", stub });
  const doc = dom.window.document;

  const review = root.querySelector(".banner-review");
  assert.ok(review, "the banner offers Review");
  review.click();
  await settle();

  const table = doc.querySelector(".review-overlay .diff-table");
  assert.ok(table, "Review opens the two-column value table");
  const rows = new Map(
    [...table.querySelectorAll("tbody tr")].map((tr) => [
      tr.querySelector(".diff-path").textContent,
      {
        running: tr.querySelector(".diff-running").textContent,
        pending: tr.querySelector(".diff-pending").textContent,
      },
    ]),
  );
  assert.deepEqual(
    rows.get("local_model[llama-leaf].description"),
    { running: "defined in the leaf", pending: "saved last session" },
    "a changed value renders running against pending",
  );
  assert.equal(
    rows.get("endpoint[new-ep].api_key").pending,
    "***",
    "a pending secret stays redacted in the diff",
  );
  assert.equal(
    rows.get("endpoint[new-ep].api_key").running,
    "(absent)",
    "the running side of a new entry reads absent",
  );

  doc.querySelector(".review-close").click();
  await settle();
  assert.equal(doc.querySelector(".review-overlay"), null, "Close dismisses the dialog");
});

test("the Review dialog notes the redaction blind spot, traps Tab, and restores focus", async () => {
  const stub = dirtyStub();
  const { dom, root } = await bootApp({ key: "k", stub });
  const doc = dom.window.document;

  const review = root.querySelector(".banner-review");
  review.focus();
  review.click();
  await settle();

  const overlay = doc.querySelector(".review-overlay");
  assert.match(
    overlay.querySelector(".review-note").textContent,
    /secret values and staged \.env file edits are not shown/i,
    "the dialog says what the redacted diff cannot show",
  );

  const close = overlay.querySelector(".review-close");
  assert.equal(doc.activeElement, close, "the dialog moves focus to Close on open");
  close.dispatchEvent(
    new dom.window.KeyboardEvent("keydown", { key: "Tab", bubbles: true, cancelable: true }),
  );
  assert.equal(doc.activeElement, close, "Tab wraps inside the aria-modal card");
  close.dispatchEvent(
    new dom.window.KeyboardEvent("keydown", {
      key: "Tab",
      shiftKey: true,
      bubbles: true,
      cancelable: true,
    }),
  );
  assert.equal(doc.activeElement, close, "Shift+Tab wraps too");

  close.dispatchEvent(
    new dom.window.KeyboardEvent("keydown", { key: "Escape", bubbles: true }),
  );
  assert.equal(doc.querySelector(".review-overlay"), null, "Escape dismisses the dialog");
  assert.equal(doc.activeElement, review, "focus returns to the opener");

  // The backdrop dismisses as well.
  review.click();
  await settle();
  doc.querySelector(".review-overlay").click();
  assert.equal(doc.querySelector(".review-overlay"), null, "the backdrop dismisses the dialog");
});

test("Revert All confirms first, then calls config-revert", async () => {
  const stub = dirtyStub();
  const { dom, root } = await bootApp({ key: "k", stub });
  const doc = dom.window.document;

  root.querySelector(".revert-button").click();
  await settle();
  const dialog = doc.querySelector(".confirm-overlay");
  assert.ok(dialog, "Revert All opens a confirm dialog");
  assert.match(dialog.textContent, /Revert all pending changes\?/);

  dialog.querySelector(".button-outline").click();
  await settle();
  assert.equal(
    stub.calls.find((c) => c.url.endsWith("/admin/config-revert")),
    undefined,
    "Cancel reverts nothing",
  );

  root.querySelector(".revert-button").click();
  await settle();
  doc.querySelector(".confirm-overlay .button-danger").click();
  await settle();

  const call = stub.calls.find((c) => c.url.endsWith("/admin/config-revert"));
  assert.equal(call?.init.method, "POST", "the confirmed revert POSTs config-revert");
  assert.equal(root.querySelector(".apply-button"), null, "the pair clears after revert");
});

/** Confirms the open Revert All dialog and lets the revert settle. */
async function confirmRevert(root, doc) {
  root.querySelector(".revert-button").click();
  await settle();
  doc.querySelector(".confirm-overlay .button-danger").click();
  await settle();
}

test("Revert All discards a model's unsaved edits along with the shadows", async () => {
  const stub = dirtyStub();
  const { dom, root } = await bootApp({ key: "k", stub });

  navigate(dom, "#/local/llama-leaf");
  await settle();
  const description = root.querySelector(".field-row[data-key='description'] textarea");
  description.value = "typed but never saved";
  description.dispatchEvent(new dom.window.Event("change"));
  await settle();
  assert.ok(root.querySelector(".dirty-dot"), "the unsaved edit raises the dirty dot");
  assert.equal(root.querySelector(".detail-save").disabled, false, "Save arms for the edit");

  await confirmRevert(root, dom.window.document);

  assert.equal(root.querySelector(".apply-button"), null, "the pair clears after revert");
  assert.equal(root.querySelector(".dirty-dot"), null, "the dirty dot goes with the revert");
  assert.equal(root.querySelector(".field-reset"), null, "the field reset goes too");
  assert.equal(root.querySelector(".detail-save").disabled, true, "Save disarms");
  assert.equal(
    root.querySelector(".field-row[data-key='description'] textarea").value,
    "defined in the leaf",
    "the field shows the running value again",
  );
});

test("a failed Revert All keeps the unsaved edits", async () => {
  const stub = dirtyStub();
  const fetch = stub.fetchFn;
  stub.fetchFn = async (input, init = {}) => {
    if (String(input).endsWith("/admin/config-revert")) {
      return jsonResponse({ error: "the shadow is locked" }, 500);
    }
    return fetch(input, init);
  };
  const { dom, root } = await bootApp({ key: "k", stub });

  navigate(dom, "#/local/llama-leaf");
  await settle();
  const description = root.querySelector(".field-row[data-key='description'] textarea");
  description.value = "typed but never saved";
  description.dispatchEvent(new dom.window.Event("change"));
  await settle();

  await confirmRevert(root, dom.window.document);
  assert.ok(root.ownerDocument.querySelector(".toast-error"), "the failure surfaces as a toast");
  // A failed revert notifies nobody, so the pane still shows its last
  // paint; a route round-trip repaints from the store's real state.
  navigate(dom, "#/local");
  await settle();
  navigate(dom, "#/local/llama-leaf");
  await settle();

  assert.ok(root.querySelector(".dirty-dot"), "the edit survives the failed revert");
  assert.equal(root.querySelector(".detail-save").disabled, false, "Save stays armed");
  assert.equal(
    root.querySelector(".field-row[data-key='description'] textarea").value,
    "typed but never saved",
    "the field keeps the typed value",
  );
  assert.ok(root.querySelector(".apply-button"), "the pair stays while the shadows remain");
});

test("Revert All discards a draft model", async () => {
  const stub = dirtyStub();
  const { dom, root } = await bootApp({ key: "k", stub });

  navigate(dom, "#/local");
  await settle();
  root.querySelector(".toolbar-add-local").click();
  await settle();
  const names = () => [...root.querySelectorAll(".model-name")].map((el) => el.textContent);
  assert.ok(names().includes("new-local-model"), "the draft joins the list before the revert");

  await confirmRevert(root, dom.window.document);

  assert.ok(!names().includes("new-local-model"), "the draft goes with the revert");
});

test("Revert All discards the Settings view's unsaved edits", async () => {
  const stub = dirtyStub();
  const { dom, root } = await bootApp({ key: "k", stub });

  navigate(dom, "#/settings/gateway");
  await settle();
  const bind = root.querySelector(".field-row[data-key='bind'] input");
  const original = bind.value;
  bind.value = "0.0.0.0:9999";
  bind.dispatchEvent(new dom.window.Event("change"));
  await settle();
  assert.ok(root.querySelector(".dirty-dot"), "the unsaved edit raises the dirty dot");
  assert.equal(root.querySelector(".card-save").disabled, false, "Save arms for the edit");

  await confirmRevert(root, dom.window.document);

  assert.equal(root.querySelector(".dirty-dot"), null, "the dirty dot goes with the revert");
  assert.equal(root.querySelector(".card-save").disabled, true, "Save disarms");
  assert.equal(
    root.querySelector(".field-row[data-key='bind'] input").value,
    original,
    "the field shows the running value again",
  );
});

test("a Revert All that lands while the Settings view is unmounted clears it for the next mount", async () => {
  const stub = dirtyStub();
  const { dom, root } = await bootApp({ key: "k", stub });

  navigate(dom, "#/settings/gateway");
  await settle();
  const bind = root.querySelector(".field-row[data-key='bind'] input");
  const original = bind.value;
  bind.value = "0.0.0.0:9999";
  bind.dispatchEvent(new dom.window.Event("change"));
  await settle();
  assert.ok(root.querySelector(".dirty-dot"), "the unsaved edit raises the dirty dot");
  assert.equal(root.querySelector(".card-save").disabled, false, "Save arms for the edit");

  navigate(dom, "#/local");
  await settle();
  await confirmRevert(root, dom.window.document);
  assert.equal(root.querySelector(".apply-button"), null, "the revert landed while unmounted");

  navigate(dom, "#/settings/gateway");
  await settle();
  assert.equal(root.querySelector(".dirty-dot"), null, "the unmounted revert cleared the edit");
  assert.equal(root.querySelector(".card-save").disabled, true, "Save stays disarmed");
  assert.equal(
    root.querySelector(".field-row[data-key='bind'] input").value,
    original,
    "the field shows the running value again",
  );
});

test("a successful Apply raises no client-side speech toast; the gateway's outcome decides", async () => {
  const config = modelsFixture();
  const pending = structuredClone(config);
  pending.stt_model[0].source = "models/ggml-large-v3.bin";
  const stub = gatewayStub({
    key: "k",
    config,
    pending,
    dirty: { dirty: true, pending_files: ["gateway.toml"], changed_sections: ["stt_model"] },
  });
  const { root } = await bootApp({ key: "k", stub });

  root.querySelector(".apply-button").click();
  await settle();

  assert.ok(root.querySelector(".toast-success"), "the apply succeeded");
  assert.equal(
    [...root.querySelectorAll(".toast")].filter((toast) => /speech-to-text/.test(toast.textContent))
      .length,
    0,
    "only the gateway's outcome raises a speech restart toast",
  );
  assert.equal(root.querySelector(".banner-restart").hidden, true, "no restart was reported");
});

test("an Apply reporting restart_required raises the banner and the restart toast", async (t) => {
  const config = modelsFixture();
  const pending = structuredClone(config);
  pending.stt_model[0].source = "models/ggml-large-v3.bin";
  const stub = gatewayStub({
    key: "k",
    config,
    pending,
    dirty: { dirty: true, pending_files: ["gateway.toml"], changed_sections: ["stt_model"] },
    applyOutcome: { applied: ["gateway.toml"], reloaded: false, restart_required: true },
  });
  // However the test ends, advance the config generation so the restart
  // poll's next tick clears the banner instead of rescheduling forever.
  t.after(async () => {
    stub.state.configGeneration = "generation-2";
    await new Promise((resolve) => setTimeout(resolve, 1_050));
  });
  const { root } = await bootApp({ key: "k", stub });

  root.querySelector(".apply-button").click();
  await settle();

  const banner = root.querySelector(".banner-restart");
  assert.equal(banner.hidden, false, "restart_required raises the restart banner");
  assert.ok(
    [...root.querySelectorAll(".toast-success")].some((toast) =>
      /restart the gateway to finish/.test(toast.textContent),
    ),
    "the restart-required success toast shows",
  );
  assert.equal(root.querySelectorAll(".toast").length, 1, "one toast, no speech duplicate");
});

/** Polls `predicate` until it holds, failing with `what` after `ms`. */
async function until(predicate, what, ms = 2_000) {
  const deadline = Date.now() + ms;
  while (!predicate()) {
    assert.ok(Date.now() < deadline, `${what} within ${ms} ms`);
    await new Promise((resolve) => setTimeout(resolve, 5));
  }
}

/** Restart waits short enough for a test to see them end. */
const FAST_RESTART = { restartPollMs: 5, restartTimeoutMs: 200 };

/** The texts of every toast of `kind` on the page. */
function toastTexts(root, kind) {
  return [...root.ownerDocument.querySelectorAll(`.toast-${kind}`)].map(
    (toast) => toast.textContent,
  );
}

/** A stub with a pending change that takes a restart: an STT model edit. */
function restartStub(options = {}) {
  const config = modelsFixture();
  const pending = structuredClone(config);
  pending.stt_model[0].source = "models/ggml-large-v3.bin";
  return gatewayStub({
    key: "k",
    config,
    pending,
    dirty: {
      dirty: true,
      pending_files: ["gateway.toml"],
      changed_sections: ["stt_model"],
      restart_required: true,
    },
    applyOutcome: { applied: ["gateway.toml"], reloaded: false, restart_required: true },
    ...options,
  });
}

test("a supervised gateway labels a change that takes a restart Restart to Apply", async () => {
  const stub = restartStub({ supervised: true });
  const { root } = await bootApp({ key: "k", stub });

  assert.equal(root.querySelector(".apply-button").textContent, "Restart to Apply (1)");
  assert.equal(
    root.querySelector(".banner-apply").textContent,
    "Restart to Apply",
    "the previous-session banner words its Apply the same way",
  );
});

test("an unsupervised gateway keeps Apply for a change that takes a restart", async () => {
  const stub = restartStub();
  const { root } = await bootApp({ key: "k", stub });

  assert.equal(root.querySelector(".apply-button").textContent, "Apply (1)");
  assert.equal(root.querySelector(".banner-apply").textContent, "Apply");
});

test("a supervised gateway keeps Apply for a change that applies live", async () => {
  const stub = dirtyStub();
  stub.state.supervised = true;
  const { root } = await bootApp({ key: "k", stub });

  assert.equal(root.querySelector(".apply-button").textContent, "Apply (1)");
});

test("Restart to Apply applies, restarts, and waits for the new gateway", async () => {
  const stub = restartStub({ supervised: true });
  const { root } = await bootApp({ key: "k", stub, options: FAST_RESTART });

  // The overlay opens with the click, before the apply's first await.
  root.querySelector(".apply-button").click();
  assert.match(
    root.ownerDocument.querySelector(".apply-overlay h2")?.textContent ?? "",
    /Restarting gateway/,
    "the overlay says the gateway is restarting",
  );

  await until(
    () => toastTexts(root, "success").some((text) => /gateway restarted/.test(text)),
    "the restart's success toast",
  );

  const urls = stub.calls.map((call) => call.url);
  const apply = urls.findIndex((url) => url.endsWith("/admin/config-apply"));
  const restart = urls.findIndex((url) => url.endsWith("/admin/restart"));
  assert.ok(apply !== -1 && restart > apply, "the restart follows the apply");
  assert.equal(stub.state.restartCalls, 1, "one restart");
  assert.equal(root.querySelector(".apply-button"), null, "nothing is pending");
  assert.equal(root.querySelector(".banner-restart").hidden, true, "no manual restart is asked for");
  assert.equal(root.querySelector(".banner-restart-failure").hidden, true, "no failure");
  assert.equal(root.ownerDocument.querySelector(".apply-overlay"), null, "the overlay closes");
});

test("a Restart to Apply whose gateway never comes back fails the overlay", async () => {
  const stub = restartStub({ supervised: true, restartStalls: true });
  const { root } = await bootApp({ key: "k", stub, options: FAST_RESTART });

  root.querySelector(".apply-button").click();

  await until(
    () => toastTexts(root, "error").some((text) => /did not come back/.test(text)),
    "the timeout's error toast",
  );
  assert.match(
    root.ownerDocument.querySelector(".apply-overlay .field-error")?.textContent ?? "",
    /did not come back/,
    "the overlay holds the failure",
  );
  assert.equal(
    toastTexts(root, "success").length,
    0,
    "a restart that never finished does not report success",
  );
});

test("a Restart to Apply that rolls back raises the failure banner with the log tail", async () => {
  const stub = restartStub({
    supervised: true,
    restartFailureAfterRestart: {
      at: "2026-12-03T00:00:00Z",
      exit: 1,
      log_tail: "error: configuration error\n  caused by: RUNVIL_TEST_KEY is not set",
    },
  });
  const { root } = await bootApp({ key: "k", stub, options: FAST_RESTART });

  root.querySelector(".apply-button").click();

  await until(
    () => toastTexts(root, "error").some((text) => /restarted on the previous one/.test(text)),
    "the rollback's error toast",
  );
  const banner = root.querySelector(".banner-restart-failure");
  assert.equal(banner.hidden, false, "the failure banner shows");
  assert.match(banner.textContent, /Restart failed; your changes were restored as pending/);
  assert.match(
    banner.querySelector("details pre").textContent,
    /RUNVIL_TEST_KEY is not set/,
    "the disclosure holds the failed gateway's log tail",
  );
  assert.equal(toastTexts(root, "success").length, 0, "a rollback does not report success");
});

test("a gateway that reports a rolled-back restart shows the failure banner at load", async () => {
  const stub = gatewayStub({
    key: "k",
    config: modelsFixture(),
    supervised: true,
    restartFailure: { at: "2026-12-03T00:00:00Z", exit: 1, log_tail: "error: boot failed" },
  });
  const { root } = await bootApp({ key: "k", stub });

  const banner = root.querySelector(".banner-restart-failure");
  assert.equal(banner.hidden, false, "the banner shows for the reported rollback");
  assert.equal(banner.querySelector("details pre").textContent, "error: boot failed");
});
