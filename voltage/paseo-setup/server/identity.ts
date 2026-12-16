import { randomBytes, randomUUID } from "node:crypto";
import { constants } from "node:fs";
import { link, lstat, mkdir, open, rm } from "node:fs/promises";
import { homedir } from "node:os";
import { join } from "node:path";
import { identityErrnos, identityFailureMessage, type IdentityFailure } from "../shared/identity";

const directory = () => join(homedir(), ".config", "buzz-paseo-setup");
const keyPath = () => join(directory(), "owner.key");

/**
 * An identity failure that carries only allowlisted codes. Its message is the
 * fixed copy for those codes, so nothing that reaches a log, a job message or
 * the client can hold a key, a path, a raw exception or request input.
 */
export class IdentityError extends Error {
  constructor(readonly failure: IdentityFailure) {
    super(identityFailureMessage(failure));
  }
}

type Stage = NonNullable<IdentityFailure["stage"]>;

/**
 * Classifies `error`: an `IdentityError` keeps its codes, a filesystem error
 * at `stage` becomes "storage", anything else "unexpected". Only an
 * allowlisted errno is kept.
 */
export function classifyIdentityError(error: unknown, stage?: Stage): IdentityFailure {
  if (error instanceof IdentityError) return error.failure;
  const errno = (error as NodeJS.ErrnoException | undefined)?.code;
  return {
    code: stage ? "storage" : "unexpected",
    ...(stage && { stage }),
    ...(identityErrnos.includes(errno as never) && { errno: errno as IdentityFailure["errno"] }),
  };
}

const fail = (failure: IdentityFailure): never => { throw new IdentityError(failure); };

async function step<T>(stage: Stage, operation: () => Promise<T>): Promise<T> {
  try { return await operation(); } catch (error) { throw new IdentityError(classifyIdentityError(error, stage)); }
}

// Paseo Desktop runs plugins on Electron's Node, whose BoringSSL has no
// secp256k1. This module never does curve arithmetic: the bundled Ghost Kitchen CLI,
// whose rust-secp256k1 signs every request, derives each public key through
// `Derive` (`buzz paseo identity`, run locally).

/** Derives the x-only public key of a hex private key, or throws `IdentityError`. */
export type Derive = (privateKey: string) => Promise<string>;

/** The secp256k1 group order: a private key is a scalar in [1, N). */
const N = 0xfffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364141n;

/** Checks a 64-hex private key's form and range; derives nothing. */
function validKey(privateKey: string) {
  const scalar = /^[0-9a-f]{64}$/.test(privateKey) ? BigInt(`0x${privateKey}`) : 0n;
  return scalar !== 0n && scalar < N;
}

function generateKey() {
  for (;;) {
    const candidate = randomBytes(32).toString("hex");
    if (validKey(candidate)) return candidate;
  }
}

async function checkDirectory() {
  const info = await lstat(directory());
  if (!info.isDirectory() || info.uid !== process.getuid?.() || (info.mode & 0o077) !== 0)
    fail({ code: "unsafe_directory" });
}

/** The saved private key, checked for owner-only storage and form; null when none is saved. */
export async function readSavedKey(): Promise<string | null> {
  try {
    await checkDirectory();
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return null;
    throw new IdentityError(classifyIdentityError(error, "read"));
  }
  let file;
  try {
    file = await open(keyPath(), constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
  } catch (error) {
    const errno = (error as NodeJS.ErrnoException).code;
    if (errno === "ENOENT") return null;
    // O_NOFOLLOW refuses a symlink with ELOOP (EMLINK on some BSDs).
    if (errno === "ELOOP" || errno === "EMLINK") fail({ code: "unsafe_file" });
    throw new IdentityError(classifyIdentityError(error, "read"));
  }
  try {
    const info = await step("read", () => file.stat());
    if (!info.isFile() || info.uid !== process.getuid?.() || (info.mode & 0o077) !== 0)
      fail({ code: "unsafe_file" });
    const contents = Buffer.alloc(65);
    const { bytesRead } = await step("read", () => file.read(contents));
    const privateKey = contents.toString("utf8", 0, bytesRead);
    if (bytesRead !== 64 || !validKey(privateKey)) fail({ code: "invalid_saved_key" });
    return privateKey;
  } finally {
    await file.close().catch(() => {
      // The descriptor is released with the process; the read result stands.
    });
  }
}

/** The saved identity with its public key, derived by the bundled CLI; null when none is saved. */
export async function readIdentity(derive: Derive) {
  const privateKey = await readSavedKey();
  return privateKey === null ? null : { privateKey, pubkey: await derive(privateKey) };
}

// NIP-19 nsec is Bech32 with a 32-byte payload and a six-symbol checksum.
function decodeNsec(nsec: string): string {
  const alphabet = "qpzry9x8gf2tvdw0s3jn54khce6mua7l";
  if (!/^nsec1[0-9a-z]{58}$/.test(nsec)) fail({ code: "invalid_key" });
  const symbols = [...nsec.slice(5)].map((char) => alphabet.indexOf(char));
  if (symbols.includes(-1)) fail({ code: "invalid_key" });
  let checksum = 1;
  for (const symbol of [3, 3, 3, 3, 0, 14, 19, 5, 3, ...symbols]) {
    const top = checksum >>> 25;
    checksum = ((checksum & 0x1ffffff) << 5) ^ symbol;
    for (const [bit, generator] of [
      0x3b6a57b2, 0x26508e6d, 0x1ea119fa, 0x3d4233dd, 0x2a1462b3,
    ].entries()) {
      if (top & (1 << bit)) checksum ^= generator;
    }
  }
  if (checksum !== 1 || (symbols[51] & 15) !== 0) fail({ code: "invalid_key" });
  const bytes: number[] = [];
  let buffer = 0;
  let bits = 0;
  for (const symbol of symbols.slice(0, -6)) {
    buffer = (buffer << 5) | symbol;
    bits += 5;
    if (bits >= 8) {
      bits -= 8;
      bytes.push((buffer >>> bits) & 255);
    }
  }
  return Buffer.from(bytes).toString("hex");
}

/** Parses a hex or nsec private key to hex; throws `IdentityError` "invalid_key". */
export function parsePrivateKey(input: string) {
  const value = input.trim();
  const lower = value.toLowerCase();
  if (lower.startsWith("nsec1") && value !== lower && value !== value.toUpperCase()) fail({ code: "invalid_key" });
  const privateKey = lower.startsWith("nsec1") ? decodeNsec(lower) : lower;
  if (!validKey(privateKey)) fail({ code: "invalid_key" });
  return privateKey;
}

/**
 * Saves a new or imported identity once, owner-only, and returns the identity
 * this host uses. Every failure is an `IdentityError` with allowlisted codes,
 * including those `derive` throws.
 */
export async function createIdentity(derive: Derive, input?: string) {
  const imported = input === undefined ? null : parsePrivateKey(input);
  const reuse = async (existing: string) => {
    if (imported && existing !== imported) fail({ code: "different_identity" });
    return { privateKey: existing, pubkey: await derive(existing) };
  };
  const existing = await readSavedKey();
  if (existing) return reuse(existing);

  await step("create_directory", () => mkdir(directory(), { recursive: true, mode: 0o700 }));
  await step("check_directory", checkDirectory);
  const privateKey = imported ?? generateKey();
  // Derive before saving: a key the CLI refuses, or a CLI that cannot start,
  // leaves nothing on disk.
  const identity = { privateKey, pubkey: await derive(privateKey) };
  const temporary = join(directory(), randomUUID());
  const file = await step("write", () => open(temporary, "wx", 0o600));
  try {
    try {
      await step("write", () => file.writeFile(identity.privateKey));
      await step("sync", () => file.sync());
    } finally {
      await file.close().catch(() => {
        // The written and synced file is complete; the descriptor closes with the process.
      });
    }
    // The final name becomes visible only after the key is written. Concurrent
    // clicks or daemon processes reuse the first identity that was published.
    try {
      await link(temporary, keyPath());
      return identity;
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== "EEXIST")
        throw new IdentityError(classifyIdentityError(error, "publish"));
      const saved = await readSavedKey();
      if (saved) return reuse(saved);
      throw new IdentityError(classifyIdentityError(error, "publish"));
    }
  } finally {
    // The temporary file is a private copy in the private folder. Failing to
    // remove it does not undo a published key or replace an earlier error.
    await rm(temporary, { force: true }).catch(() => {});
  }
}
