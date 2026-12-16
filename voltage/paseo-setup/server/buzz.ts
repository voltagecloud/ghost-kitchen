import { createHash } from "node:crypto";
import { createReadStream, createWriteStream } from "node:fs";
import { Transform } from "node:stream";
import { pipeline } from "node:stream/promises";
import { mkdir, mkdtemp, rm, stat } from "node:fs/promises";
import { isAbsolute, join } from "node:path";
import release from "../shared/release.json";
import { spawn } from "node:child_process";
import { homedir, tmpdir } from "node:os";
import { IdentityError, readSavedKey } from "./identity";

let cleanupWarning = false;
/** Whether private staging cleanup needs attention on this host. */
export const cleanupWarningPending = () => cleanupWarning;
async function cleanupTemporary(path: string) {
  await abortable(rm(path, { recursive: true, force: true }), AbortSignal.timeout(5_000)).catch(warnCleanup);
}
function warnCleanup() {
  cleanupWarning = true;
  console.warn("buzz-setup warning: cli_cleanup");
}

const MAX_OUTPUT_BYTES = 256 * 1024;

import type { HostTarget } from "../shared/settings";
import type { identityCliCodes } from "../shared/identity";

/**
 * The bundled Ghost Kitchen CLI could not be selected, verified or started, or the
 * system stopped it. Its message is fixed copy ending in an allowlisted
 * `(code: cli_…)`, so callers can show it apart from relay or manager errors.
 */
export class CliStartError extends Error {
  constructor(message: string, readonly code: (typeof identityCliCodes)[number]) {
    super(`${message} (code: ${code})`);
  }
}

export function configured(target?: HostTarget) {
  return (
    process.platform !== "win32" &&
    (!release.binarySha256 || !!target?.bundleDirectory) &&
    (target ? target.enabled && !!target.relay && !!target.manager :
      process.env.BUZZ_PASEO_SETUP_ENABLED === "1" && !!process.env.BUZZ_RELAY_URL && !!process.env.BUZZ_MANAGER_PUBKEY) &&
    !process.env.BUZZ_PASEO_OWNER &&
    !process.env.BUZZ_AUTH_TAG
  );
}

export async function runBuzz(args: string[], input: string, timeout: number, signal: AbortSignal, target?: HostTarget, onDeviceCode?: (message: string) => void) {
  if (!configured(target)) throw new Error("Configure Ghost Kitchen on this personal Paseo host first.");
  const privateKey = process.env.BUZZ_PRIVATE_KEY || await readSavedKey().catch(() => {
    throw new CliStartError("Could not read the saved Ghost Kitchen identity. Check the identity folder ownership and 700/600 permissions in Troubleshoot first run.", "cli_identity_read");
  });
  if (!privateKey) throw new Error("Create a Ghost Kitchen identity before running setup.");
  return runCli(args, input, timeout, signal, target, privateKey, onDeviceCode);
}

/**
 * The x-only public key of `privateKey`, from the bundled CLI's
 * `paseo identity`, which runs locally and contacts nothing. The key travels
 * only in the child's environment, as for every other command. Failures are
 * `IdentityError`s with allowlisted codes.
 */
export async function derivePublicKey(privateKey: string, target: HostTarget | undefined, signal: AbortSignal): Promise<string> {
  let result;
  try {
    result = await runCli(["paseo", "identity"], "", 30_000, signal, target, privateKey);
  } catch (error) {
    if (error instanceof CliStartError) throw new IdentityError({ code: "cli_start", cli: error.code });
    throw new IdentityError({ code: "derive_failed" });
  }
  if (result.code !== 0) {
    throw new IdentityError({ code: result.stderr.includes("invalid BUZZ_PRIVATE_KEY") ? "invalid_key" : "derive_failed" });
  }
  let pubkey: unknown;
  try { pubkey = JSON.parse(result.stdout)?.pubkey; } catch { pubkey = undefined; }
  if (typeof pubkey !== "string" || !/^[0-9a-f]{64}$/.test(pubkey)) throw new IdentityError({ code: "derive_failed" });
  return pubkey;
}

/**
 * Whether Node's child_process debug logger is on. It prints every spawn's
 * environment, which carries the owner key, to the host's stderr.
 */
export function childProcessDebugLogging(value = process.env.NODE_DEBUG ?? "") {
  return value.split(",").some((pattern) => pattern.trim() !== "" && new RegExp(
    `^${pattern.trim().replace(/[|\\{}()[\]^$+?.]/g, "\\$&").replace(/\*/g, ".*")}$`, "i",
  ).test("child_process"));
}

/**
 * The owner this plugin acts for when it runs on the hosted daemon, whose
 * environment holds only the gateway key; null on a personal host.
 */
export function hostedOwner(): string | null {
  const owner = process.env.BUZZ_PASEO_OWNER ?? "";
  return /^[0-9a-f]{64}$/.test(owner) && !process.env.BUZZ_AUTH_TAG && !!process.env.BUZZ_PRIVATE_KEY && !!process.env.BUZZ_RELAY_URL
    ? owner
    : null;
}

/**
 * Run the hosted daemon's own `buzz` with its gateway key and relay. The
 * relay decides every write against the owner's grant to that key.
 */
export async function runHostedBuzz(args: string[], input: string, timeout: number, signal: AbortSignal, manager?: string) {
  if (!hostedOwner()) throw new Error("This action runs only on your hosted Paseo daemon.");
  return runCli(args, input, timeout, signal, undefined, process.env.BUZZ_PRIVATE_KEY!, undefined, true, manager);
}

let hostedManagerKey: { key: string; until: number } | undefined;
/** How long a manager key read from NIP-11 is reused, so a rotation is picked up. */
const MANAGER_KEY_MS = 5 * 60_000;
/**
 * The Sandbox manager's public key for the hosted daemon:
 * `BUZZ_SANDBOX_MANAGER_PUBKEY`, or the relay's NIP-11 `sandbox_manager`.
 * Both are public; the relay is the daemon's own. The environment wins; a
 * NIP-11 key is reused for 5 minutes. `BUZZ_MANAGER_PUBKEY` is not read: on
 * the daemon it names the optional manager agent, not the Sandbox manager.
 */
export async function hostedManager(signal: AbortSignal): Promise<string> {
  const valid = (key: unknown): key is string => typeof key === "string" && /^[0-9a-f]{64}$/.test(key);
  if (valid(process.env.BUZZ_SANDBOX_MANAGER_PUBKEY)) return process.env.BUZZ_SANDBOX_MANAGER_PUBKEY;
  if (hostedManagerKey && Date.now() < hostedManagerKey.until) return hostedManagerKey.key;
  let url: URL;
  try { url = new URL(process.env.BUZZ_RELAY_URL ?? ""); } catch { throw new Error("The hosted daemon has no relay address."); }
  url.protocol = url.protocol === "ws:" ? "http:" : "https:";
  const response = await fetch(url, { headers: { Accept: "application/nostr+json" }, redirect: "error",
    signal: AbortSignal.any([signal, AbortSignal.timeout(10_000)]) }).catch(() => null);
  const info = response?.ok ? await response.json().catch(() => null) as { sandbox_manager?: unknown } | null : null;
  if (!valid(info?.sandbox_manager)) throw new Error("The relay does not name a Sandbox manager for hosted accounts yet. Ask your operator.");
  hostedManagerKey = { key: info.sandbox_manager, until: Date.now() + MANAGER_KEY_MS };
  return info.sandbox_manager;
}

async function runCli(args: string[], input: string, timeout: number, signal: AbortSignal, target: HostTarget | undefined, privateKey: string, onDeviceCode?: (message: string) => void, hosted = false, manager?: string) {
  if (hosted ? !hostedOwner() : !configured(target)) throw new Error("Configure Ghost Kitchen on this personal Paseo host first.");
  if (childProcessDebugLogging())
    throw new CliStartError("This Paseo host logs child-process environments (NODE_DEBUG), which would expose your key. Start Paseo without NODE_DEBUG=child_process.", "cli_debug_logging");
  if (signal.aborted) throw new Error("The setup plugin stopped.");

  const started = performance.now();
  const verification = AbortSignal.any([signal, AbortSignal.timeout(timeout)]);
  let launched = false;
  let temporary: string | undefined;
  try {
  if (release.binarySha256 && !hosted) {
    const created = mkdtemp(join(tmpdir(), "buzz-setup-cli-"));
    // A filesystem call cannot be cancelled. Remove any empty directory that
    // arrives after the deadline; no executable or credential is written there.
    void created.then(path => {
      if (verification.aborted) void cleanupTemporary(path);
    }, () => {});
    temporary = await abortable(created, verification).catch(() => {
      throw new CliStartError("Could not create private executable staging. Check temporary disk space and write access, then retry.", "cli_staging");
    });
  }
  let executable = "buzz";
  if (release.binarySha256 && !hosted) {
    if (!target?.bundleDirectory || !isAbsolute(target.bundleDirectory))
      throw new CliStartError("Select the permanent extracted Ghost Kitchen Setup bundle directory on this host.", "cli_bundle_directory");
    if (release.platform !== process.platform || release.arch !== process.arch)
      throw new CliStartError("Download the Ghost Kitchen Setup bundle for this host’s operating system and architecture.", "cli_platform");
    executable = join(temporary!, "buzz");
    await stageExecutable(join(target.bundleDirectory, "bin", "buzz"), executable, release.binarySha256, verification, 128 * 1024 * 1024);
  }
  const helperEnv: Record<string, string> = {};
  if (args[0] === "paseo" && args[1] === "login" && !hosted) {
    if (!temporary || !target?.bundleDirectory || !release.codexSha256)
      throw new Error("Install a matching private Ghost Kitchen Setup bundle with its verified Codex sign-in helper.");
    const helper = join(temporary, "codex");
    await stageExecutable(join(target.bundleDirectory, "bin", "codex"), helper, release.codexSha256, verification, 512 * 1024 * 1024);
    const home = join(temporary, "codex-home");
    await mkdir(home, { mode: 0o700 });
    helperEnv.BUZZ_SETUP_CODEX_EXECUTABLE = helper;
    helperEnv.BUZZ_SETUP_CODEX_HOME = home;
  }
  verification.throwIfAborted();
  return await new Promise<{ code: number | null; stdout: string; stderr: string }>((resolve, reject) => {
    const remaining = timeout - (performance.now() - started);
    if (remaining <= 0) { reject(new CliStartError("Ghost Kitchen timed out before launch. Check local disk responsiveness, then retry.", "cli_timeout")); return; }
    verification.throwIfAborted();
    const child = spawn(executable, ["--format", "json", ...args], {
      cwd: homedir(),
      env: { ...process.env, ...helperEnv, BUZZ_PRIVATE_KEY: privateKey, ...(target ? { BUZZ_RELAY_URL: target.relay, BUZZ_MANAGER_PUBKEY: target.manager } : {}),
        ...(hosted && manager ? { BUZZ_MANAGER_PUBKEY: manager } : {}) },
      detached: true,
      stdio: ["pipe", "pipe", "pipe"],
    });
    launched = true;
    let failure: string | undefined;
    const stop = (reason: string) => {
      failure ??= reason;
      if (child.pid === undefined) return;
      try {
        process.kill(-child.pid, "SIGKILL");
      } catch (error) {
        if ((error as NodeJS.ErrnoException).code !== "ESRCH") child.kill("SIGKILL");
      }
    };
    const abort = () => stop("The setup plugin stopped. Check your Ghost Kitchen daemon before retrying.");
    const timer = setTimeout(
      () => stop("Ghost Kitchen timed out. Check your daemon before retrying."),
      remaining,
    );
    signal.addEventListener("abort", abort, { once: true });

    const stdout: Buffer[] = [];
    const stderr: Buffer[] = [];
    let outputBytes = 0;
    const capture = (chunks: Buffer[]) => (chunk: Buffer) => {
      outputBytes += chunk.length;
      if (outputBytes > MAX_OUTPUT_BYTES) {
        stop("Ghost Kitchen returned too much output.");
      } else {
        chunks.push(chunk);
        if (chunks === stderr && onDeviceCode) {
          const code = Buffer.concat(stderr).toString("utf8").match(/enter ([A-Z0-9]{4}-[A-Z0-9]{4,6})\./)?.[1];
          if (code) onDeviceCode(`Open https://auth.openai.com/codex/device and enter ${code}. Complete only the sign-in you started here.`);
        }
      }
    };
    child.stdout.on("data", capture(stdout));
    child.stderr.on("data", capture(stderr));
    child.stdin.on("error", () => {
      // A command can reject input before reading it. Its exit supplies the result.
    });
    let startFailure: CliStartError | undefined;
    child.on("error", (error: NodeJS.ErrnoException) => {
      startFailure =
        error.code === "ENOENT"
          ? new CliStartError("Install the Ghost Kitchen CLI on this Paseo host.", "cli_missing")
          : new CliStartError("Could not start the bundled Ghost Kitchen CLI.", "cli_spawn");
    });
    child.on("close", (code, killedBy) => {
      clearTimeout(timer);
      signal.removeEventListener("abort", abort);
      if (failure) reject(failure.startsWith("Ghost Kitchen timed out") ? new CliStartError("Ghost Kitchen timed out. Check the relay and manager connection, then refresh to read current state before retrying a write.", "cli_timeout") : new Error(failure));
      else if (startFailure) reject(startFailure);
      // Only this module's own stop sends SIGKILL with a reason; any other
      // signal came from the system, such as macOS refusing to run the file.
      else if (code === null && killedBy)
        reject(new CliStartError(`The system stopped the bundled Ghost Kitchen CLI (${killedBy}) before it finished. On macOS, see Troubleshoot first run in the setup guide.`, "cli_signal"));
      else
        resolve({
          code,
          stdout: Buffer.concat(stdout).toString("utf8").trim(),
          stderr: Buffer.concat(stderr).toString("utf8").trim(),
        });
    });

    if (signal.aborted) abort();
    child.stdin.end(input);
  });
  } catch (error) {
    if (!launched && verification.aborted)
      throw new CliStartError("Executable staging timed out or was cancelled. Retry when this host is ready.", "cli_timeout");
    throw error;
  } finally {
    if (temporary) await cleanupTemporary(temporary);
  }
}

async function abortable<T>(pending: Promise<T>, signal: AbortSignal): Promise<T> {
  signal.throwIfAborted();
  let abort: () => void = () => {};
  const cancelled = new Promise<never>((_resolve, reject) => {
    abort = () => reject(new Error("Ghost Kitchen executable verification was cancelled."));
    signal.addEventListener("abort", abort, { once: true });
  });
  try { return await Promise.race([pending, cancelled]); }
  finally { signal.removeEventListener("abort", abort); }
}

async function stageExecutable(source: string, destination: string, expected: string, signal: AbortSignal, limit: number) {
  const metadata = await abortable(stat(source), signal).catch(() => null);
  if (!metadata?.isFile() || metadata.size > limit) throw new CliStartError("Cannot read the bundled executable. Select the matching extracted directory.", "cli_unreadable");
  const hash = createHash("sha256");
  let bytes = 0;
  await pipeline(createReadStream(source), new Transform({
    transform(chunk, _encoding, callback) {
      bytes += chunk.length;
      if (bytes > limit) return callback(new Error("The bundled executable exceeds its size limit."));
      hash.update(chunk); callback(null, chunk);
    },
  }), createWriteStream(destination, { flags: "wx", mode: 0o700 }), { signal }).catch(() => {
    throw new CliStartError(signal.aborted ? "Executable staging timed out or was cancelled. Retry when this host is ready." : "Could not stage the bundled executable. Check bundle read access and temporary disk space, then retry.", signal.aborted ? "cli_timeout" : "cli_staging");
  });
  if (hash.digest("hex") !== expected) throw new CliStartError("The bundled executable does not match this plugin release. Install and select the same revision’s complete bundle.", "cli_mismatch");
}
