// Preload only in synthetic startup tests. Keep the real fs.ReadStream,
// including its outstanding read and destroy behavior.
import fs from "node:fs";
import childProcess from "node:child_process";
import { syncBuiltinESMExports } from "node:module";

if (!process.send) {
  const fork = childProcess.fork;
  childProcess.fork = (module, args, options) => fork(module, args, {
    ...options, execArgv: ["--import", import.meta.url],
  });
  syncBuiltinESMExports();
} else {
  const open = fs.createReadStream;
  fs.createReadStream = (file, options) => {
    if (!file.endsWith("/a.json")) return open(file, options);
    const read = (fd, ...args) => {
      fs.writeFileSync(file + ".held", String(process.pid));
      if (file.includes("never-")) return setInterval(() => {}, 60_000);
      return setTimeout(() => fs.read(fd, ...args), 31_500);
    };
    return open(file, { ...options, fs: { open: fs.open, close: fs.close, read } });
  };
  syncBuiltinESMExports();
}
