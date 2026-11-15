// Fails unless every text a license limits (texts.json `limits`) has its directory in wrangler.toml's
// `run_worker_first` for production and QA: without it, Workers Static Assets would serve its book files whole.
//   node scripts/check-limited-routes.mjs build/text/texts.json crates/cloudflare/wrangler.toml
import { readFileSync } from "node:fs";

const [textsPath, tomlPath] = process.argv.slice(2);
const limited = JSON.parse(readFileSync(textsPath, "utf8")).filter((t) => t.limits).map((t) => t.id);
const toml = readFileSync(tomlPath, "utf8");
// Every `run_worker_first = [...]` line (top level and environments); environments inherit [assets].
const lines = [...toml.matchAll(/^\s*run_worker_first\s*=\s*\[([^\]]*)\]/gm)].map((m) => m[1]);
if (!lines.length) throw new Error(`${tomlPath}: no run_worker_first`);
const missing = limited.filter((id) => lines.some((l) => !l.includes(`"/text/${id}/*"`)));
if (missing.length) {
  console.error(`${tomlPath}: run_worker_first lacks "/text/<id>/*" for ${missing.join(", ")} (their book files would be public)`);
  process.exit(1);
}
