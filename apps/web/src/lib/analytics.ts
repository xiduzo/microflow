// Umami analytics loader.
//
// apps/web ships as BOTH the web app (microflow.tech) and the Tauri desktop
// app (microflow studio). Both report to the one "microflow" Umami website.
// The hostname tells them apart: the desktop app reports as tauri.localhost.
//
// Tracking only runs in production builds — `tauri dev` and `vite dev` must not
// pollute the dashboard.
const UMAMI_SRC = "https://umami.xiduzo.com/script.js";

const WEBSITE_ID = "684c5535-70c9-4910-971b-475241663ff8";

type TrackData = Record<string, string | number | boolean>;

declare global {
  interface Window {
    umami?: { track: (event: string, data?: TrackData) => void };
  }
}

// Fire a custom event. No-ops when the umami script is absent (dev builds,
// ad-blockers). Event data must stay low-cardinality: types, ids and counts —
// never flow content, node config values or credentials.
export function track(event: string, data?: TrackData): void {
  if (typeof window === "undefined") return;
  try {
    window.umami?.track(event, data);
  } catch {
    // analytics must never break the app
  }
}

export function loadAnalytics(): void {
  if (!import.meta.env.PROD) return;
  if (typeof document === "undefined") return;
  if (document.querySelector(`script[src="${UMAMI_SRC}"]`)) return;

  const script = document.createElement("script");
  script.defer = true;
  script.src = UMAMI_SRC;
  script.dataset.websiteId = WEBSITE_ID;
  document.head.appendChild(script);
}
