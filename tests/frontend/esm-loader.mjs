// Node 18.19+ / 20+ ESM loader hook so browser ES modules under static/**/*.js
// load cleanly as ESM without requiring a root package.json "type": "module".

import fs from "node:fs";
import { fileURLToPath } from "node:url";

export async function load(url, context, nextLoad) {
  if (url.startsWith("file:") && url.includes("/static/") && url.endsWith(".js")) {
    const filePath = fileURLToPath(url);
    const source = await fs.promises.readFile(filePath, "utf8");
    return {
      format: "module",
      shortCircuit: true,
      source,
    };
  }
  return nextLoad(url, context);
}
