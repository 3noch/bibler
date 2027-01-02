// PWA install prompt: captures Chrome/Edge's `beforeinstallprompt` as early as possible (before mount) and detects
// iOS browsers (which have no prompt event, so tapping Install shows short "Share -> Add to Home Screen" steps).
// Never shown when already running as an installed app (standalone display mode).
import { createSignal } from "solid-js";

interface BeforeInstallPromptEvent extends Event {
  prompt(): Promise<void>;
  userChoice: Promise<{ outcome: "accepted" | "dismissed" }>;
}

const DISMISSED_KEY = "bible-tags/install-dismissed/v1";

const isStandalone = () =>
  matchMedia("(display-mode: standalone)").matches ||
  (navigator as { standalone?: boolean }).standalone === true;

const isIos = () =>
  /iPad|iPhone|iPod/.test(navigator.userAgent) ||
  (navigator.platform === "MacIntel" && navigator.maxTouchPoints > 1);

const isMobile = () => isIos() || matchMedia("(pointer: coarse)").matches;

const readDismissed = () => {
  try {
    return localStorage.getItem(DISMISSED_KEY) === "1";
  } catch {
    return false;
  }
};

const [installed, setInstalled] = createSignal(isStandalone());
const [deferred, setDeferred] = createSignal<BeforeInstallPromptEvent | null>(null);
const [dismissed, setDismissed] = createSignal(readDismissed());

if (typeof window !== "undefined") {
  window.addEventListener("beforeinstallprompt", (e) => {
    if (!isMobile()) return;
    e.preventDefault();
    setDeferred(e as BeforeInstallPromptEvent);
  });
  window.addEventListener("appinstalled", () => {
    setInstalled(true);
    setDeferred(null);
  });
  matchMedia("(display-mode: standalone)").addEventListener?.("change", (e) => {
    if (e.matches) {
      setInstalled(true);
      setDeferred(null);
    }
  });
}

/** Whether the app can currently be installed (native prompt ready, or iOS browser outside standalone). */
export const canInstall = () => !installed() && (deferred() !== null || isIos());

/** First-visit install banner: mobile only, until cleared or installed. */
export const showInstallBanner = () => canInstall() && isMobile() && !dismissed();

/** "Install app" row in the menu: mobile only, after the first-visit banner is cleared. */
export const showInstallInMenu = () => canInstall() && isMobile() && dismissed();

export function dismissInstallBanner() {
  setDismissed(true);
  try {
    localStorage.setItem(DISMISSED_KEY, "1");
  } catch {
    // private mode: stays dismissed for this session
  }
}

/** Trigger the native install prompt when available. Returns `"ios"` when manual iOS steps should be shown. */
export async function triggerInstall(): Promise<"accepted" | "dismissed" | "ios" | "unavailable"> {
  const ev = deferred();
  if (ev) {
    setDeferred(null);
    try {
      await ev.prompt();
      const { outcome } = await ev.userChoice;
      if (outcome === "accepted") setInstalled(true);
      else dismissInstallBanner();
      return outcome;
    } catch {
      return "unavailable";
    }
  }
  if (isIos() && !installed()) {
    dismissInstallBanner();
    return "ios";
  }
  return "unavailable";
}
