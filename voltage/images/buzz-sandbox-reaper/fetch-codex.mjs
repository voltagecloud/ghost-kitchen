// Use the same package and SHA-512 integrity as the worker image.
import { createHash } from "node:crypto";
import { readFileSync, writeFileSync } from "node:fs";
const arch = { amd64: "x64", arm64: "arm64" }[process.env.TARGETARCH];
const { packages } = JSON.parse(readFileSync("package-lock.json", "utf8"));
const { resolved, integrity } = packages["node_modules/@openai/codex-linux-" + arch];
const response = await fetch(resolved);
if (!response.ok) throw new Error("Codex download failed");
const data = Buffer.from(await response.arrayBuffer());
if ("sha512-" + createHash("sha512").update(data).digest("base64") !== integrity) {
    throw new Error("Codex integrity mismatch");
}
writeFileSync("codex.tgz", data);
