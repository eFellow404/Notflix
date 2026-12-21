// Static integrity tests: syntax checking, ES module import/export graph & cycle detection,
// Service Worker SHELL_ASSETS completeness, and index.html DOM ID verification.

import test from "node:test";
import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import fs from "node:fs";
import path from "node:path";

import { CSS_DIR, JS_DIR, STATIC_DIR } from "./helpers.mjs";

function listFiles(dir, ext) {
  return fs
    .readdirSync(dir, { withFileTypes: true })
    .filter((d) => d.isFile() && d.name.endsWith(ext))
    .map((d) => d.name)
    .sort();
}

/**
 * Strip JS line & block comments while preserving string/template literals and regex literals
 * conservatively enough for top-level import/export & byId/onById scanning.
 */
function stripComments(source) {
  let out = "";
  let i = 0;
  const n = source.length;
  let state = "code"; // code | single | double | template | lineComment | blockComment

  while (i < n) {
    const ch = source[i];
    const next = source[i + 1];

    if (state === "lineComment") {
      if (ch === "\n") {
        state = "code";
        out += "\n";
      }
      i += 1;
      continue;
    }

    if (state === "blockComment") {
      if (ch === "*" && next === "/") {
        state = "code";
        i += 2;
      } else {
        if (ch === "\n") out += "\n";
        i += 1;
      }
      continue;
    }

    if (state === "single" || state === "double" || state === "template") {
      out += ch;
      if (ch === "\\" && i + 1 < n) {
        out += next;
        i += 2;
        continue;
      }
      if (
        (state === "single" && ch === "'") ||
        (state === "double" && ch === '"') ||
        (state === "template" && ch === "`")
      ) {
        state = "code";
      }
      i += 1;
      continue;
    }

    // state === "code"
    if (ch === "/" && next === "/") {
      state = "lineComment";
      i += 2;
      continue;
    }
    if (ch === "/" && next === "*") {
      state = "blockComment";
      i += 2;
      continue;
    }
    if (ch === "'") {
      state = "single";
      out += ch;
      i += 1;
      continue;
    }
    if (ch === '"') {
      state = "double";
      out += ch;
      i += 1;
      continue;
    }
    if (ch === "`") {
      state = "template";
      out += ch;
      i += 1;
      continue;
    }

    out += ch;
    i += 1;
  }
  return out;
}

function parseNamedList(clause) {
  const items = [];
  const inner = clause.replace(/^\{|\}$/g, "");
  for (const raw of inner.split(",")) {
    const part = raw.trim();
    if (!part) continue;
    const asMatch = part.match(/^([A-Za-z_$][\w$]*)\s+as\s+([A-Za-z_$][\w$]*)$/);
    if (asMatch) {
      items.push({ original: asMatch[1], local: asMatch[2] });
    } else {
      const id = part.match(/^([A-Za-z_$][\w$]*)$/);
      if (id) items.push({ original: id[1], local: id[1] });
    }
  }
  return items;
}

function parseModuleStaticGraph(filePath) {
  const raw = fs.readFileSync(filePath, "utf8");
  const code = stripComments(raw);

  const imports = []; // { specifier, names: string[], hasDefault: boolean, isNamespace: boolean }
  const localExports = new Set();
  const reExports = []; // { specifier, names: {original, local}[] }
  const starReExports = []; // specifier[]

  // Match static import statements (must be at statement start / newline / semicolon)
  const importRe =
    /(?:^|[;\n])\s*import\s+([\s\S]*?)\s+from\s+["']([^"']+)["']\s*;?/g;
  for (const m of code.matchAll(importRe)) {
    const clause = m[1].trim();
    const specifier = m[2];
    const entry = { specifier, names: [], hasDefault: false, isNamespace: false };

    if (/^\*\s+as\s+[A-Za-z_$][\w$]*$/.test(clause)) {
      entry.isNamespace = true;
    } else {
      const braceMatch = clause.match(/\{([\s\S]*?)\}/);
      if (braceMatch) {
        for (const item of parseNamedList(braceMatch[1])) {
          entry.names.push(item.original);
        }
        const beforeBrace = clause.slice(0, braceMatch.index).replace(/,\s*$/, "").trim();
        if (beforeBrace) entry.hasDefault = true;
      } else if (/^[A-Za-z_$][\w$]*$/.test(clause)) {
        entry.hasDefault = true;
      }
    }
    imports.push(entry);
  }

  // Side-effect imports: import "./foo.js";
  const sideEffectRe = /(?:^|[;\n])\s*import\s+["']([^"']+)["']\s*;?/g;
  for (const m of code.matchAll(sideEffectRe)) {
    imports.push({ specifier: m[1], names: [], hasDefault: false, isNamespace: false });
  }

  // Re-export star: export * from "./foo.js" or export * as ns from "./foo.js"
  const exportStarRe =
    /(?:^|[;\n])\s*export\s+\*(?:\s+as\s+([A-Za-z_$][\w$]*))?\s+from\s+["']([^"']+)["']\s*;?/g;
  for (const m of code.matchAll(exportStarRe)) {
    const nsName = m[1];
    const specifier = m[2];
    if (nsName) {
      localExports.add(nsName);
      imports.push({ specifier, names: [], hasDefault: false, isNamespace: true });
    } else {
      starReExports.push(specifier);
      imports.push({ specifier, names: [], hasDefault: false, isNamespace: true });
    }
  }

  // Re-export named: export { a, b as c } from "./foo.js"
  const exportFromRe =
    /(?:^|[;\n])\s*export\s+\{([^{}]*)\}\s+from\s+["']([^"']+)["']\s*;?/g;
  for (const m of code.matchAll(exportFromRe)) {
    const list = parseNamedList(m[1]);
    const specifier = m[2];
    reExports.push({ specifier, names: list });
    for (const item of list) {
      localExports.add(item.local);
    }
    imports.push({
      specifier,
      names: list.map((item) => item.original),
      hasDefault: false,
      isNamespace: false,
    });
  }

  // Local named export block: export { a, b as c }; (not followed by `from`)
  const exportBlockRe = /(?:^|[;\n])\s*export\s+\{([^{}]*)\}(?!\s*from\b)/g;
  for (const m of code.matchAll(exportBlockRe)) {
    for (const item of parseNamedList(m[1])) {
      localExports.add(item.local);
    }
  }

  // Export default
  if (/(?:^|[;\n])\s*export\s+default\b/.test(code)) {
    localExports.add("default");
  }

  // Export declarations: function / async function / class / const / let / var
  const exportDeclRe =
    /(?:^|[;\n])\s*export\s+(?:async\s+function\*?|function\*?|class|const|let|var)\s+([A-Za-z_$][\w$]*)/g;
  for (const m of code.matchAll(exportDeclRe)) {
    localExports.add(m[1]);
  }

  return { imports, localExports, reExports, starReExports };
}

function resolveImportPath(fromFile, specifier) {
  if (specifier.startsWith("/static/")) {
    return path.join(STATIC_DIR, specifier.slice("/static/".length));
  }
  if (specifier.startsWith("./") || specifier.startsWith("../")) {
    return path.resolve(path.dirname(fromFile), specifier);
  }
  return null;
}

function checkJsSyntax(file, { isModule = true } = {}) {
  return new Promise((resolve, reject) => {
    const args = isModule ? ["--input-type=module", "--check"] : ["--check", file];
    const child = execFile(process.execPath, args, (err, _stdout, stderr) => {
      if (err) {
        reject(
          new Error(
            `Syntax check failed for ${path.relative(STATIC_DIR, file)}:\n${stderr || err.message}`,
          ),
        );
      } else {
        resolve();
      }
    });
    if (isModule) {
      child.stdin.end(fs.readFileSync(file, "utf8"));
    }
  });
}

test("syntax-checks every JS file in static/ (app.js, sw.js, js/*.js)", async () => {
  const tasks = [
    { file: path.join(STATIC_DIR, "app.js"), isModule: true },
    { file: path.join(STATIC_DIR, "sw.js"), isModule: false },
    ...listFiles(JS_DIR, ".js").map((f) => ({ file: path.join(JS_DIR, f), isModule: true })),
  ];

  // Bounded concurrency pool so all files check cleanly in ~1-2 seconds
  const concurrency = 8;
  let nextIdx = 0;
  const workers = Array.from({ length: Math.min(concurrency, tasks.length) }, async () => {
    while (nextIdx < tasks.length) {
      const idx = nextIdx++;
      await checkJsSyntax(tasks[idx].file, { isModule: tasks[idx].isModule });
    }
  });
  await Promise.all(workers);
});

test("ES module graph has zero missing files, zero missing named exports, and zero circular imports", () => {
  const moduleFiles = [
    path.join(STATIC_DIR, "app.js"),
    ...listFiles(JS_DIR, ".js").map((f) => path.join(JS_DIR, f)),
  ];

  const graph = new Map();
  for (const file of moduleFiles) {
    graph.set(file, parseModuleStaticGraph(file));
  }

  const missingTargets = [];
  const adjacency = new Map();
  for (const [file, info] of graph.entries()) {
    const deps = [];
    for (const imp of info.imports) {
      const resolved = resolveImportPath(file, imp.specifier);
      if (!resolved) continue;
      if (!fs.existsSync(resolved)) {
        missingTargets.push(
          `${path.relative(STATIC_DIR, file)} -> ${imp.specifier} (resolved: ${resolved})`,
        );
      } else {
        deps.push(resolved);
      }
    }
    adjacency.set(file, deps);
  }
  assert.deepEqual(missingTargets, [], `Missing import targets:\n${missingTargets.join("\n")}`);

  // Compute full exported names per module (including transitive `export * from`)
  const resolvedExportsCache = new Map();
  function getAllExports(file, visiting = new Set()) {
    if (resolvedExportsCache.has(file)) return resolvedExportsCache.get(file);
    if (visiting.has(file)) return new Set();
    visiting.add(file);

    const info = graph.get(file);
    if (!info) return new Set();
    const exportsSet = new Set(info.localExports);
    for (const spec of info.starReExports) {
      const target = resolveImportPath(file, spec);
      if (target && graph.has(target)) {
        for (const name of getAllExports(target, visiting)) {
          if (name !== "default") exportsSet.add(name);
        }
      }
    }
    resolvedExportsCache.set(file, exportsSet);
    return exportsSet;
  }

  const missingExports = [];
  for (const [file, info] of graph.entries()) {
    for (const imp of info.imports) {
      const target = resolveImportPath(file, imp.specifier);
      if (!target || !graph.has(target)) continue;
      const targetExports = getAllExports(target);
      for (const name of imp.names) {
        if (!targetExports.has(name)) {
          missingExports.push(
            `${path.relative(STATIC_DIR, file)} imports "${name}" from ${imp.specifier}, but it is not exported`,
          );
        }
      }
      if (imp.hasDefault && !targetExports.has("default")) {
        missingExports.push(
          `${path.relative(STATIC_DIR, file)} default-imports from ${imp.specifier}, which has no default export`,
        );
      }
    }
  }
  assert.deepEqual(missingExports, [], `Missing named exports:\n${missingExports.join("\n")}`);

  // Detect circular imports via DFS 3-color traversal
  const color = new Map(); // 0=unvisited, 1=visiting, 2=done
  const stack = [];
  const cycles = [];

  function dfs(node) {
    color.set(node, 1);
    stack.push(node);
    for (const next of adjacency.get(node) || []) {
      const c = color.get(next) || 0;
      if (c === 1) {
        const idx = stack.indexOf(next);
        const cycle = [...stack.slice(idx), next].map((p) => path.relative(STATIC_DIR, p));
        cycles.push(cycle.join(" -> "));
      } else if (c === 0) {
        dfs(next);
      }
    }
    stack.pop();
    color.set(node, 2);
  }

  for (const file of moduleFiles) {
    if ((color.get(file) || 0) === 0) {
      dfs(file);
    }
  }
  assert.deepEqual(cycles, [], `Circular ES module imports detected:\n${cycles.join("\n")}`);
});

test("sw.js SHELL_ASSETS lists every JS, CSS, and required shell asset", () => {
  const swSrc = fs.readFileSync(path.join(STATIC_DIR, "sw.js"), "utf8");
  const match = swSrc.match(/const\s+SHELL_ASSETS\s*=\s*\[([\s\S]*?)\];/);
  assert.ok(match, "Could not find SHELL_ASSETS array in static/sw.js");

  const shellAssets = new Set();
  for (const m of match[1].matchAll(/["']([^"']+)["']/g)) {
    shellAssets.add(m[1]);
  }

  const requiredAssets = [
    "/",
    "/manifest.json",
    "/static/icon.svg",
    "/static/app.js",
    "/static/wasm/notflix_wasm.js",
    "/static/wasm/notflix_wasm_bg.wasm",
    ...listFiles(CSS_DIR, ".css").map((f) => `/static/css/${f}`),
    ...listFiles(JS_DIR, ".js").map((f) => `/static/js/${f}`),
  ];

  const missingFromShell = requiredAssets.filter((asset) => !shellAssets.has(asset));
  assert.deepEqual(
    missingFromShell,
    [],
    `Assets missing from sw.js SHELL_ASSETS:\n${missingFromShell.join("\n")}`,
  );

  // Also ensure no stale /static/* entries in SHELL_ASSETS point to non-existent files
  const staleEntries = [];
  for (const asset of shellAssets) {
    if (!asset.startsWith("/static/")) continue;
    const diskPath = path.join(STATIC_DIR, asset.slice("/static/".length));
    if (!fs.existsSync(diskPath)) {
      staleEntries.push(asset);
    }
  }
  assert.deepEqual(
    staleEntries,
    [],
    `Stale non-existent entries in sw.js SHELL_ASSETS:\n${staleEntries.join("\n")}`,
  );
});

test("every literal byId(...) and onById(...) call references an existing ID in static/index.html", () => {
  const html = fs.readFileSync(path.join(STATIC_DIR, "index.html"), "utf8");
  const htmlIds = new Set();
  for (const m of html.matchAll(/\bid\s*=\s*(?:"([^"]+)"|'([^']+)')/g)) {
    htmlIds.add(m[1] || m[2]);
  }
  assert.ok(htmlIds.size > 20, "Expected static/index.html to contain DOM element IDs");

  const files = [
    path.join(STATIC_DIR, "app.js"),
    ...listFiles(JS_DIR, ".js").map((f) => path.join(JS_DIR, f)),
  ];

  const missingIds = [];
  const callRe = /\b(?:onById|byId)\(\s*["']([^"']+)["']/g;
  for (const file of files) {
    const code = stripComments(fs.readFileSync(file, "utf8"));
    for (const m of code.matchAll(callRe)) {
      const id = m[1];
      if (!htmlIds.has(id)) {
        missingIds.push(`${path.relative(STATIC_DIR, file)}: #${id}`);
      }
    }
  }

  assert.deepEqual(
    missingIds,
    [],
    `byId/onById references missing from static/index.html:\n${missingIds.join("\n")}`,
  );
});
