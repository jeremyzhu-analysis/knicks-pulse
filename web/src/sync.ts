import type { SyncOutcome } from "./api/SyncOutcome.ts";
import type { SyncStatus } from "./api/SyncStatus.ts";
import { dateTime } from "./format.ts";
import { snapshot } from "./snapshot.ts";

let checkedAt: string | null = snapshot?.checkedAt ?? null;
let state: "idle" | "checking" | "failed" | "refused" | "limited" = "idle";
/** What the last check of this page load did; empty before one finishes. */
let outcome = "";
let onAdded: () => void = () => {};

const count = (n: number, one: string, many: string) => `${n} ${n === 1 ? one : many}`;

function told(result: SyncOutcome): string {
  if (result.busy) return "A check is already running.";
  if (result.added > 0) return `Stored ${count(result.added, "new game", "new games")}.`;
  if (result.updated > 0) return `No new game. Refreshed ${count(result.updated, "recent game", "recent games")}.`;
  return "No new game.";
}

/** What the line says about the last check. */
function line(): string {
  const last = checkedAt ? `Checked ${dateTime(checkedAt)}` : "Not checked yet";
  if (state === "checking") return "Checking for new games…";
  if (state === "failed") return `Check failed. ${last}`;
  if (state === "refused") return `The server refused this browser's sync secret. ${last}`;
  if (state === "limited") return `Too many checks. Try again in a minute. ${last}`;
  return `${outcome} ${last}`.trim();
}

/** The header's line about the last check, with the button that starts one. */
export function syncControl(): string {
  // An exported page has no server to ask.
  if (snapshot) return `<span id="sync">${checkedAt ? `Snapshot checked ${dateTime(checkedAt)}` : "Snapshot"}</span>`;
  // Only a browser that holds the secret can start a check, so only it gets the button.
  const button = localStorage.getItem(SECRET_KEY)
    ? ` <button type="button" data-sync${state === "checking" ? " disabled" : ""}>Check for new games</button>`
    : "";
  return `<span id="sync"><span>${line()}</span>${button}</span>`;
}

/**
 * Brings the control on screen up to date. `settled` marks the line as the
 * end of a check, which the stylesheet fades in. The button stays the same
 * element, so it keeps keyboard focus and finishes its press transition.
 */
function paint(settled = false): void {
  const control = document.getElementById("sync");
  const text = control?.querySelector("span");
  if (!text) return;
  // A new element, because the fade only runs on one the page hasn't drawn.
  const next = document.createElement("span");
  next.textContent = line();
  if (settled) next.className = "settled";
  text.replaceWith(next);
  const button = control?.querySelector("button");
  if (!button) return;
  if (localStorage.getItem(SECRET_KEY)) button.disabled = state === "checking";
  else button.remove();
}

/** Where the browser keeps the sync secret. */
const SECRET_KEY = "knicks.syncSecret";

/**
 * Stores the secret of an address ending in "#sync=<secret>" and takes it out
 * of the address bar and this history entry. That address is how the owner
 * turns the button on in a browser. Call before the hash is read as a view.
 */
export function keepSecret(): void {
  const given = /^#sync=(.+)$/.exec(location.hash)?.[1];
  if (given === undefined || snapshot) return;
  try {
    localStorage.setItem(SECRET_KEY, decodeURIComponent(given));
  } catch (error) {
    // A stray "%" can't be decoded; the address is cleaned all the same.
    console.error(error);
  }
  history.replaceState(null, "", location.pathname + location.search);
}

async function check(): Promise<void> {
  if (state === "checking") return;
  const secret = localStorage.getItem(SECRET_KEY);
  if (!secret) return;
  state = "checking";
  paint();
  try {
    const res = await fetch("/api/sync", { method: "POST", headers: { authorization: `Bearer ${secret}` } });
    if (res.status === 401 || res.status === 403) {
      // The button goes with it, until the owner opens the "#sync=" address again.
      localStorage.removeItem(SECRET_KEY);
      state = "refused";
      paint(true);
      return;
    }
    if (res.status === 429) {
      state = "limited";
      paint(true);
      return;
    }
    if (!res.ok) throw new Error(`/api/sync answered ${res.status}`);
    const result = (await res.json()) as SyncOutcome;
    checkedAt = result.checkedAt;
    outcome = told(result);
    state = "idle";
    if (result.added > 0) onAdded();
  } catch (error) {
    console.error(error);
    state = "failed";
  }
  paint(true);
}

/**
 * Shows when the data was last checked and wires the button that starts a
 * check. Call once per page load; `added` runs after a check that stored a
 * new game.
 */
export async function startSync(added: () => void): Promise<void> {
  if (snapshot) return;
  onAdded = added;
  document.addEventListener("click", (event) => {
    if (event.target instanceof Element && event.target.closest("[data-sync]")) void check();
  });
  try {
    const res = await fetch("/api/sync");
    if (res.ok) checkedAt = ((await res.json()) as SyncStatus).checkedAt;
    paint();
  } catch (error) {
    console.error(error);
  }
}
