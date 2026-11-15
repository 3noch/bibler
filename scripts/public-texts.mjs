// Copies the texts a static host may serve whole: every text in build/text except those a license limits (their
// book files are read a page at a time through a server: docs/text-format.md). Writes <out>/texts.json without them,
// then checks that no limited text's directory is under <out>.
//   node scripts/public-texts.mjs build/text build/pages/text
import { cpSync, existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const [from, to] = process.argv.slice(2);
if (!from || !to) throw new Error("usage: public-texts.mjs <text dir> <out dir>");
const texts = JSON.parse(readFileSync(join(from, "texts.json"), "utf8"));
const open = texts.filter((t) => !t.limits);
mkdirSync(to, { recursive: true });
for (const t of open) cpSync(join(from, t.id), join(to, t.id), { recursive: true });
writeFileSync(join(to, "texts.json"), JSON.stringify(open, null, 2) + "\n");

// (By path: a limited text may share files with an open one, as the BSB-R test text does with the BSB.)
const leaked = texts.filter((t) => t.limits && existsSync(join(to, t.id))).map((t) => t.id);
if (leaked.length) {
  console.error(`limited texts' files in ${to}: ${leaked.join(", ")}`);
  process.exit(1);
}
console.log(`${to}: ${open.map((t) => t.id).join(", ")} (left out: ${texts.filter((t) => t.limits).map((t) => t.id).join(", ") || "none"})`);
