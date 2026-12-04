// Composition root for the gateway config SPA. Boot detects the mode:
// the workshop panel (`?mode=panel`) mounts the desk without medallion
// or key prompt - its API access goes through the postMessage bridge to the
// workshop, which forwards calls with the bearer key attached, so the
// key never enters this frame - while standalone mounts the key prompt
// first (when no key is stored) and then the live desk: tab bar,
// profile switcher, hash router, and the progress subscription. In
// panel mode the workshop owns all progress display, so the desk never
// subscribes to the progress stream and instead announces apply and
// revert actions to the parent.

import "shared-ui/tokens.css";
import "./styles/base.css";
import "shared-ui/controls.css";
import "shared-ui/dropdown.css";
import "shared-ui/progress.css";
import "./styles/controls.css";
import "./styles/layout.css";

import { createApplyOverlay } from "./components/apply-overlay";
import { confirmDialog } from "./components/confirm-modal";
import { mountKeyPrompt } from "./components/key-prompt";
import { createProfileSwitcher } from "./components/profile-switcher";
import { openReviewDiff } from "./components/review-diff";
import { createStatusBar } from "./components/status-bar";
import { createTabBar } from "./components/tab-bar";
import type { TabBar } from "./components/tab-bar";
import { createToastStack } from "shared-ui/toast";
import { startRouter } from "./router";
import { ConfigStore } from "./services/config-store";
import { GatewayApi, GatewayHttpError } from "./services/gateway-api";
import type { FetchLike, GatewayStatus } from "./services/gateway-api";
import { HfApi } from "./services/hf-api";
import { PanelBridge, parseBridgeOrigin, type BridgeWindow } from "./services/panel-bridge";
import { SheetStore } from "./services/sheet-store";
import { createDiscoverPage } from "./pages/discover-page";
import { createCloudModelsPage } from "./pages/cloud-models-page";
import { createModelsPage } from "./pages/models-page";
import { createProfilesPage } from "./pages/profiles-page";
import { createSecretsPage } from "./pages/secrets-page";
import { createSettingsPage } from "./pages/settings-page";

export { API_KEY_STORAGE_KEY, GatewayApi, GatewayHttpError } from "./services/gateway-api";
export { SheetStore } from "./services/sheet-store";
export {
  canonicalRows,
  displayRule,
  familiesFor,
  providersByTier,
} from "./services/cloud-cascade";
export { mergeCloudModel } from "./services/cloud-merge";
export { createDropdownControl } from "./components/dropdown-control";
export { matchRoute } from "./router";

/** The toast for an apply the user (or a revert) cancelled before its commit. */
const APPLY_CANCELLED_MESSAGE = "Apply cancelled - your pending changes are still staged";

/** The toast for a restart that rolled back to the config that booted. */
const RESTART_ROLLED_BACK_MESSAGE =
  "The gateway could not start with the new configuration - it restarted on the previous one, and your changes are pending again";

/** The text of the banner a rolled-back restart raises. */
const RESTART_FAILED_BANNER = "Restart failed; your changes were restored as pending.";

/** How long a restart waits for the restarted gateway to answer. */
const RESTART_TIMEOUT_MS = 60_000;

/** How often a restart polls `config_generation` for the new gateway. */
const RESTART_POLL_MS = 1_000;

/** The window surface boot needs; tests hand in a jsdom window. */
export interface BootWindow {
  /** Location for mode detection (search) and routing (hash). */
  location: { hash: string; search: string };
  /** Where the bearer key lives for the session. */
  sessionStorage: Storage;
  /** Event registration for `hashchange`. */
  addEventListener(type: string, listener: () => void): void;
  /** Event removal, so a torn-down desk leaves no listener behind. */
  removeEventListener(type: string, listener: () => void): void;
}

/** Injectable boot dependencies; production uses the browser globals. */
export interface BootOptions {
  /** The window; defaults to the global one. */
  win?: BootWindow;
  /** The transport; defaults to the global fetch. */
  fetchFn?: FetchLike;
  /** Panel-mode outgoing-post seam; production posts to the parent window. */
  bridgePost?: (message: unknown) => void;
  /** Panel-mode bridge reply deadline override, for tests. */
  bridgeTimeoutMs?: number;
  /** Sheet-store poll interval override, for tests. */
  sheetPollMs?: number;
  /** Restart wait bound override, for tests. */
  restartTimeoutMs?: number;
  /** Restart wait poll interval override, for tests. */
  restartPollMs?: number;
}

/** Boots the SPA into `root`. */
export function boot(root: HTMLElement, options: BootOptions = {}): void {
  const win = options.win ?? (window as unknown as BootWindow);
  const fetchFn = options.fetchFn ?? ((input, init) => fetch(input, init));
  const params = new URLSearchParams(win.location.search);

  if (params.get("mode") === "panel") {
    // The panel is an iframe in the Workshop, so the Workshop page's own
    // `contextmenu` suppression does not reach inside the frame.
    root.ownerDocument.addEventListener("contextmenu", (event) => event.preventDefault(), true);
    mountPanelMode(root, win, params.get("bridge"), options);
    return;
  }

  const api = new GatewayApi({ fetchFn, storage: win.sessionStorage });
  // Each remount (401 -> prompt -> desk) first tears the old screen's
  // router and progress subscription down, so cycles never stack them.
  let dispose: () => void = () => undefined;
  const showPrompt = () => {
    dispose();
    dispose = () => undefined;
    mountKeyPrompt(root, { api, onSuccess: showDesk });
  };
  const showDesk = () => {
    dispose();
    dispose = mountLiveDesk(root, win, api, null, options);
  };
  // Any 401 clears the stored key and returns to the prompt.
  api.onUnauthorized = showPrompt;
  if (api.hasKey()) {
    showDesk();
  } else {
    // The `/auth` handoff lands here with an HttpOnly cookie and no
    // stored key: probe once, mounting the desk when the cookie
    // authenticates and the key prompt otherwise.
    void api.hasAmbientAuth().then((authenticated) => {
      if (authenticated) {
        showDesk();
      } else {
        showPrompt();
      }
    });
  }
}

/**
 * Boots panel mode. Without a usable `bridge` origin parameter the
 * desk stays inert (the bridge-pending banner, no network calls at
 * all). With one, the bridge announces itself to the pinned workshop
 * origin, waits for the context message, and then mounts the live
 * desk whose transport is the bridge - no sessionStorage key and no
 * direct gateway fetch exist in this frame.
 */
function mountPanelMode(
  root: HTMLElement,
  win: BootWindow,
  bridgeParam: string | null,
  options: BootOptions,
): void {
  const origin = parseBridgeOrigin(bridgeParam);
  if (origin === null) {
    mountPanelPending(root, win);
    return;
  }
  const bridge = new PanelBridge({
    win: win as unknown as BridgeWindow,
    origin,
    post: options.bridgePost,
    timeoutMs: options.bridgeTimeoutMs,
  });
  // Whether the iframe URL itself included a route, read before the
  // pending desk's router normalizes an empty hash to #/local: an
  // explicit hash outranks the workshop's initial-route context.
  const hadInitialHash = win.location.hash !== "";
  const disposePending = mountPanelPending(root, win);
  let mounted = false;
  bridge.onContext = (context) => {
    // Theme context: the desk's CSS keys off the attribute, and any
    // later context message keeps it fresh without remounting.
    root.setAttribute("data-theme", context.theme);
    if (mounted) {
      return;
    }
    mounted = true;
    disposePending();
    if (!hadInitialHash && context.route.startsWith("#/")) {
      win.location.hash = context.route;
    }
    const api = new GatewayApi({ fetchFn: bridge.fetchLike, storage: memoryStorage(), base: "" });
    mountLiveDesk(root, win, api, bridge, options);
  };
  bridge.start();
}

/**
 * An in-memory Storage stand-in for panel mode: the frame never holds a
 * bearer key, so nothing must ever reach sessionStorage.
 */
function memoryStorage(): Storage {
  const map = new Map<string, string>();
  return {
    get length() {
      return map.size;
    },
    clear: () => map.clear(),
    getItem: (key: string) => map.get(key) ?? null,
    key: (index: number) => [...map.keys()][index] ?? null,
    removeItem: (key: string) => {
      map.delete(key);
    },
    setItem: (key: string, value: string) => {
      map.set(key, value);
    },
  };
}

/**
 * Mounts the live desk and starts its data flows, in either mode:
 * standalone (`bridge` null - medallion, progress subscription, the
 * bottom status bar) or workshop panel (`bridge` set - no medallion, no
 * progress subscription, no status bar because the workshop owns
 * progress and status display, and apply/revert are announced to the
 * parent). Returns the teardown that stops the router and subscriptions.
 */
function mountLiveDesk(
  root: HTMLElement,
  win: BootWindow,
  api: GatewayApi,
  bridge: PanelBridge | null,
  options: BootOptions = {},
): () => void {
  const toasts = createToastStack();
  // The overlay's Cancel fires the queue's active-command cancel; the
  // apply route then settles as cancelled and runApply's failure path
  // closes the overlay, so only the cancel request itself needs a toast.
  const overlay = createApplyOverlay(root, {
    onCancel: async () => {
      try {
        await api.cancelActiveCommand();
      } catch (error) {
        toasts.show(error instanceof Error ? error.message : "The cancel failed", "error");
      }
    },
  });
  const store = new ConfigStore(api);
  // The cloud sheet loads on desk mount; the Cloud tab (and any other
  // subscriber) re-renders in place when it lands.
  const sheets = new SheetStore(api, options.sheetPollMs);
  sheets.start();
  let applying = false;
  let disposed = false;
  let observedConfigGeneration: string | null = null;
  let restartTimer: ReturnType<typeof setTimeout> | null = null;

  // Whether applying the pending changes restarts the gateway: they take a
  // restart, and a supervisor can run one. Otherwise Apply keeps today's
  // behavior and the restart banner asks for a manual restart.
  const restartToApply = (): boolean => store.dirty.restart_required && store.supervised;

  // Raised by any operation the gateway answers with `restart_required`
  // (a config apply touching a boot-owned section, a profile selection);
  // it polls `config_generation` and clears itself once the process
  // restarts.
  const restartBanner = document.createElement("div");
  restartBanner.className = "banner banner-warning banner-restart";
  restartBanner.hidden = true;
  restartBanner.textContent = "Restart the gateway to apply these changes.";

  // Each watch is numbered, so a restart the desk runs itself can end the
  // watch even while one of its polls is in flight.
  let restartWatch = 0;

  const watchForRestart = (): void => {
    if (restartTimer !== null) {
      clearTimeout(restartTimer);
    }
    restartWatch += 1;
    const watch = restartWatch;
    const poll = async (): Promise<void> => {
      if (disposed || watch !== restartWatch) {
        return;
      }
      try {
        const status = await api.getStatus();
        if (watch !== restartWatch) {
          return;
        }
        if (
          observedConfigGeneration !== null &&
          status.config_generation !== "" &&
          status.config_generation !== observedConfigGeneration
        ) {
          observedConfigGeneration = status.config_generation;
          restartBanner.hidden = true;
          restartTimer = null;
          return;
        }
      } catch {
        // A restart briefly drops the listener; the next poll retries.
      }
      if (disposed || watch !== restartWatch) {
        return;
      }
      restartTimer = setTimeout(() => void poll(), 1_000);
    };
    void poll();
  };

  const raiseRestartBanner = (): void => {
    restartBanner.hidden = false;
    watchForRestart();
  };

  // Resolves with the status of the gateway that replaced the one at
  // `previous`, once one answers with a new `config_generation`, or null
  // when none does within the bound. The listener drops while the gateway
  // restarts, so a failed poll retries.
  const restartTimeoutMs = options.restartTimeoutMs ?? RESTART_TIMEOUT_MS;
  const restartPollMs = options.restartPollMs ?? RESTART_POLL_MS;
  const awaitRestart = async (previous: string): Promise<GatewayStatus | null> => {
    const deadline = Date.now() + restartTimeoutMs;
    while (!disposed && Date.now() < deadline) {
      await new Promise((resolve) => setTimeout(resolve, restartPollMs));
      try {
        const status = await api.getStatus();
        if (status.config_generation !== "" && status.config_generation !== previous) {
          return status;
        }
      } catch {
        // Not answering yet.
      }
    }
    return null;
  };

  // Restarts the supervised gateway, waits for its replacement, and
  // reloads the desk from it. Returns the new gateway's status, whose
  // `restart_failure` says whether the restart rolled back to the config
  // that booted. Throws when the gateway refuses or does not come back.
  const restartGateway = async (): Promise<GatewayStatus> => {
    const previous = (await api.getStatus()).config_generation;
    await api.restart();
    const status = await awaitRestart(previous);
    if (status === null) {
      throw new Error(
        `The gateway did not come back within ${Math.round(restartTimeoutMs / 1_000)} s after the restart`,
      );
    }
    observedConfigGeneration = status.config_generation;
    // This restart is the one the banner asked for: its watch ends here,
    // because it compares against the generation just recorded.
    restartWatch += 1;
    if (restartTimer !== null) {
      clearTimeout(restartTimer);
      restartTimer = null;
    }
    restartBanner.hidden = true;
    switcher.setActiveProfile(status.profile);
    await store.load();
    return status;
  };

  // The toast that ends a restart: a rollback is an error, because the
  // gateway is running the config that booted and the change is pending.
  const announceRestart = (status: GatewayStatus, success: string): void => {
    if (status.restart_failure !== null) {
      toasts.show(RESTART_ROLLED_BACK_MESSAGE, "error");
    } else {
      toasts.show(success, "success");
    }
  };

  // The restart banner's Restart now: a profile selection, the one change
  // that needs a restart without a pending file to apply.
  const runRestart = async (): Promise<void> => {
    if (applying) {
      return;
    }
    applying = true;
    overlay.open("Restarting gateway");
    try {
      const status = await restartGateway();
      overlay.finish();
      announceRestart(status, "Gateway restarted");
    } catch (error) {
      const message = error instanceof Error ? error.message : "The restart failed";
      overlay.fail(message);
      toasts.show(message, "error");
    } finally {
      applying = false;
    }
  };

  const restartNow = document.createElement("button");
  restartNow.type = "button";
  restartNow.className = "button button-xs button-primary banner-restart-now";
  restartNow.textContent = "Restart now";
  restartNow.addEventListener("click", () => void runRestart());
  const restartText = document.createElement("span");
  restartText.textContent = restartBanner.textContent;
  restartBanner.replaceChildren(restartText, restartNow);

  // Raised while the running gateway reports a restart that rolled back:
  // it booted on the config that was running before, and the change that
  // failed is pending again. The log tail says why it failed.
  const failureBanner = document.createElement("div");
  failureBanner.className = "banner banner-restart-failure";
  failureBanner.setAttribute("role", "alert");
  failureBanner.hidden = true;
  let shownFailure: string | null = null;

  const renderRestartFailure = (): void => {
    const failure = store.restartFailure;
    if (failure === null) {
      failureBanner.hidden = true;
      shownFailure = null;
      return;
    }
    failureBanner.hidden = false;
    // Rebuilt only for a new record, so an open disclosure stays open
    // across the store's other notifications.
    if (shownFailure === failure.at) {
      return;
    }
    shownFailure = failure.at;
    const text = document.createElement("p");
    text.className = "banner-restart-failure-text";
    text.textContent = RESTART_FAILED_BANNER;
    const details = document.createElement("details");
    details.className = "restart-failure-details";
    const summary = document.createElement("summary");
    summary.textContent = "Why it failed";
    const log = document.createElement("pre");
    log.className = "restart-failure-log";
    log.textContent = failure.log_tail === "" ? "The gateway wrote no log." : failure.log_tail;
    details.append(summary, log);
    failureBanner.replaceChildren(text, details);
  };

  const switcher = createProfileSwitcher({ store, toasts, onRestartRequired: raiseRestartBanner });

  const runApply = async (): Promise<void> => {
    if (applying) {
      return;
    }
    applying = true;
    overlay.open(restartToApply() ? "Restarting gateway" : "Applying configuration");
    try {
      const outcome = await store.apply();
      if (outcome.restart_required && store.supervised) {
        // Restart to Apply: the restart lands the change, so the files, the
        // desk, and the running gateway agree again.
        const status = await restartGateway();
        overlay.finish();
        announceRestart(status, "Configuration applied and the gateway restarted");
      } else {
        overlay.finish();
        if (outcome.restart_required) {
          raiseRestartBanner();
        }
        toasts.show(
          outcome.restart_required
            ? "Configuration applied - restart the gateway to finish"
            : "Configuration applied",
          "success",
        );
      }
      bridge?.notifyAction("apply");
    } catch (error) {
      const message =
        error instanceof GatewayHttpError && error.code === "apply_cancelled"
          ? APPLY_CANCELLED_MESSAGE
          : error instanceof Error
            ? error.message
            : "The apply failed";
      overlay.fail(message);
      toasts.show(message, "error");
    } finally {
      applying = false;
    }
  };

  const runRevertAll = async (): Promise<void> => {
    const count = store.dirty.pending_files.length;
    const yes = await confirmDialog(root, {
      title: "Revert all pending changes?",
      body: `This discards the pending changes across ${count} file${count === 1 ? "" : "s"} and returns to the running configuration.`,
      confirmLabel: "Revert All",
      danger: true,
    });
    if (!yes) {
      return;
    }
    try {
      await store.revertAll();
      toasts.show("Pending changes reverted", "success");
      bridge?.notifyAction("revert");
    } catch (error) {
      toasts.show(error instanceof Error ? error.message : "The revert failed", "error");
    }
  };

  const tabBar = createTabBar({
    showMedallion: bridge === null,
    switcher: switcher.element,
    onApply: () => void runApply(),
    onRevertAll: () => void runRevertAll(),
  });

  // Pending-changes banner [INVENTED]: raised only when shadows already
  // exist when the desk loads (a previous session's saves), cleared
  // once they are applied or reverted.
  const banner = document.createElement("div");
  banner.className = "banner banner-pending";
  banner.hidden = true;
  let bannerArmed: boolean | null = null;

  const renderPendingState = (): void => {
    const count = store.dirty.pending_files.length;
    tabBar.setPendingCount(count, restartToApply());
    restartNow.hidden = !store.supervised;
    renderRestartFailure();
    if (bannerArmed === null && store.loaded && !store.loadError) {
      bannerArmed = store.dirty.dirty;
    }
    if (bannerArmed && count === 0) {
      // The previous session's shadows are gone (applied or reverted);
      // later same-session saves are not "from a previous session".
      bannerArmed = false;
    }
    if (!bannerArmed || count === 0) {
      banner.hidden = true;
      return;
    }
    banner.hidden = false;
    const text = document.createElement("span");
    text.textContent = `You have ${count} pending change${count === 1 ? "" : "s"} from a previous session.`;
    const review = document.createElement("button");
    review.type = "button";
    review.className = "button button-xs button-outline banner-review";
    review.textContent = "Review";
    review.addEventListener("click", () => openReviewDiff(root, store.pendingDiff()));
    const apply = document.createElement("button");
    apply.type = "button";
    apply.className = "button button-xs button-primary banner-apply";
    apply.textContent = restartToApply() ? "Restart to Apply" : "Apply";
    apply.addEventListener("click", () => void runApply());
    const revert = document.createElement("button");
    revert.type = "button";
    revert.className = "button button-xs button-outline banner-revert";
    revert.textContent = "Revert All";
    revert.addEventListener("click", () => void runRevertAll());
    banner.replaceChildren(text, review, apply, revert);
  };
  const unsubscribe = store.subscribe(renderPendingState);

  const bannerBox = document.createElement("div");
  bannerBox.className = "banner-stack";
  bannerBox.append(failureBanner, restartBanner, banner);
  // The bottom status bar: standalone only. Panel mode hides it - the
  // workshop owns status display there.
  const statusBar =
    bridge === null
      ? createStatusBar({ api, onError: (message) => toasts.show(message, "error") })
      : null;
  const fixed: HTMLElement[] = [toasts.element];
  if (statusBar !== null) {
    fixed.push(statusBar.element);
  }
  const main = mountChrome(root, tabBar, fixed, bannerBox);
  statusBar?.start();

  api.onHealth = (ok) => tabBar.setConnected(ok);
  const localView = createModelsPage({ store, api, toasts, scope: "local" });
  const remoteView = createModelsPage({ store, api, toasts, scope: "remote" });
  const settingsView = createSettingsPage({ store, api, toasts });
  const discoverView = createDiscoverPage({
    api,
    hf: new HfApi(api),
    store,
    toasts,
  });
  const secretsView = createSecretsPage({ store, api, toasts, sheets });
  const cloudView = createCloudModelsPage({ store, sheets, api, toasts });
  const profilesView = createProfilesPage({
    store,
    toasts,
    onRestartRequired: raiseRestartBanner,
  });
  const stopRouter = startRouter({
    win,
    main,
    onRoute: (view) => tabBar.setActivePage(view),
    views: {
      local: (target, match) => localView.mount(target, match.detail),
      remote: (target, match) => remoteView.mount(target, match.detail),
      discover: (target) => discoverView.mount(target),
      cloud: (target) => cloudView.mount(target),
      profiles: (target) => profilesView.mount(target),
      secrets: (target) => secretsView.mount(target),
      settings: (target, match) => settingsView.mount(target, match.detail),
    },
  });

  void api
    .getStatus()
    .then((status) => {
      observedConfigGeneration = status.config_generation;
      switcher.setActiveProfile(status.profile);
    })
    .catch(() => {
      // The dot already went red via onHealth; a 401 already routed to
      // the key prompt via onUnauthorized.
    });
  void store.load();
  // The live progress stream: while an apply is in flight, the hub's
  // snapshots feed the overlay's activity row. The `applying` guard
  // suffices because the boot load runs once per process and an Apply
  // queues behind it, so during an Apply the text the overlay shows is
  // the Apply's own (or the boot load it waits behind). Subscribing at
  // boot keeps the desk an independent subscriber whether or not the
  // workshop is connected. Panel mode never subscribes: the workshop
  // already consumes the same stream and owns all progress display.
  const stopProgress =
    bridge === null
      ? api.subscribeProgress((progress) => {
          if (applying) {
            overlay.observe(progress);
          }
        })
      : () => undefined;
  return () => {
    disposed = true;
    stopRouter();
    stopProgress();
    unsubscribe();
    sheets.dispose();
    statusBar?.stop();
    if (restartTimer !== null) {
      clearTimeout(restartTimer);
    }
  };
}

/**
 * Mounts the inert panel-mode desk: the same chrome minus the
 * medallion and key prompt, with no network calls at all. It shows
 * until the workshop's context message arrives (and for good when the
 * iframe URL's bridge origin is missing or unusable); the profile
 * switcher is an inert placeholder and a banner says so. Returns the
 * teardown that stops its router, so the live desk can replace it
 * cleanly.
 */
function mountPanelPending(root: HTMLElement, win: BootWindow): () => void {
  const placeholder = document.createElement("button");
  placeholder.type = "button";
  placeholder.className = "select select-sm";
  placeholder.disabled = true;
  placeholder.textContent = "Profile";

  const tabBar = createTabBar({ showMedallion: false, switcher: placeholder });

  const note = document.createElement("p");
  note.className = "banner";
  note.textContent = "Workshop bridge pending: gateway data is unavailable in panel mode.";

  const main = mountChrome(root, tabBar, [], note);
  return startRouter({ win, main, onRoute: (view) => tabBar.setActivePage(view) });
}

/**
 * Mounts the shared chrome - skip link, the tab bar's header strip with
 * the nav, then the desk layout: a content column of the optional banner
 * and the `<main>` region - followed by the fixed overlays, and returns
 * the main element.
 */
function mountChrome(
  root: HTMLElement,
  tabBar: TabBar,
  fixed: HTMLElement[],
  banner?: HTMLElement,
): HTMLElement {
  const main = document.createElement("main");
  main.id = "main";
  main.className = "desk";
  // Focusable only programmatically, as the skip link's landing spot.
  main.tabIndex = -1;

  const skip = document.createElement("a");
  skip.className = "skip-link";
  skip.href = "#main";
  skip.textContent = "Skip to main content";
  // The hash belongs to the router; focus the region directly so the
  // skip jump never rewrites the route fragment.
  skip.addEventListener("click", (event) => {
    event.preventDefault();
    main.focus();
  });

  const content = document.createElement("div");
  content.className = "desk-content";
  if (banner) {
    content.append(banner);
  }
  content.append(main);
  const layout = document.createElement("div");
  layout.className = "desk-layout";
  layout.append(content);
  root.replaceChildren(skip, tabBar.element, layout, ...fixed);
  return main;
}

const app = document.querySelector<HTMLElement>("#app");
if (app) {
  boot(app);
}
