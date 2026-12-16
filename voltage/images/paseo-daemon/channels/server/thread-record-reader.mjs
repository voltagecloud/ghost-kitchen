// Read-only child of the startup conversion. Only the parent may write
// records or checkpoints. Never send filesystem errors or paths back.
import { recordSource } from "./record-source.mjs";

process.on("disconnect", () => process.exit(0));
process.on("message", async file => {
  let source;
  try {
    source = await recordSource(file);
  } catch (error) {
    if (!error.code) throw error;
    process.send({ unreadable: true });
    return;
  }
  process.send({ source });
});
