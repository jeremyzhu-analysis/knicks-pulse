// `npm run tunnel`: a Cloudflare quick tunnel to the server `npm run serve`
// started with the same `.env`. cloudflared prints the trycloudflare.com
// address. Arguments after `--` go to cloudflared as they are.

import { spawn } from "node:child_process";

import { isLoopback, loadConfig } from "./config.ts";

/** The address cloudflared forwards to. */
function origin(host: string, port: number): string {
  return `http://${host.includes(":") ? `[${host}]` : host}:${port}`;
}

/**
 * Whether this app's server answers at `url`. cloudflared would publish
 * whatever listens on the port, so anything else there stays private.
 */
async function isServing(url: string): Promise<boolean> {
  try {
    const res = await fetch(`${url}/api/sync`, { redirect: "error", signal: AbortSignal.timeout(5000) });
    const status: unknown = res.ok ? await res.json() : null;
    return typeof status === "object" && status !== null && "checkedAt" in status;
  } catch {
    return false;
  }
}

async function main(): Promise<void> {
  const config = loadConfig();
  if (!isLoopback(config.host)) {
    // Listening on the network as well would leave a way in that skips Cloudflare.
    throw new Error(`HOST is ${config.host}; set it to 127.0.0.1 before opening a tunnel.`);
  }
  if (config.syncSecret === null) {
    console.error('SYNC_SECRET is empty: visitors can read the site, and "Check for new games" is off.');
  }
  const url = origin(config.host, config.port);
  if (!(await isServing(url))) {
    throw new Error(`The server doesn't answer at ${url}; start it with \`npm run serve\` first.`);
  }
  const child = spawn("cloudflared", ["tunnel", "--url", url, ...process.argv.slice(2)], {
    stdio: "inherit",
  });
  child.on("error", (error: NodeJS.ErrnoException) => {
    console.error(
      error.code === "ENOENT"
        ? "cloudflared isn't installed or not on the PATH. See the README, section Sharing through a Cloudflare tunnel."
        : `Error: starting cloudflared: ${error.message}`,
    );
    process.exitCode = 1;
  });
  child.on("exit", (code) => {
    process.exitCode = code ?? 0;
  });
  // Ctrl-C reaches cloudflared as well, since it shares the terminal; this
  // process then waits for it to close the tunnel.
  process.on("SIGINT", () => {});
  process.on("SIGTERM", () => child.kill("SIGTERM"));
}

try {
  await main();
} catch (error) {
  console.error(`Error: ${error instanceof Error ? error.message : String(error)}`);
  process.exitCode = 1;
}
