import { existsSync, readFileSync, readdirSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { spawnSync } from "node:child_process";

function collectJavaScript(directory) {
  return readdirSync(directory, { withFileTypes: true }).flatMap((entry) => {
    const path = join(directory, entry.name);
    return entry.isDirectory() ? collectJavaScript(path) : path.endsWith(".js") ? [path] : [];
  });
}

const files = [
  ...collectJavaScript("ui/js"),
  ...collectJavaScript("ui/signin"),
];
if (files.length === 0) {
  throw new Error("No UI JavaScript files were found.");
}

let failed = false;
for (const file of files) {
  const result = spawnSync(process.execPath, ["--check", file], { stdio: "inherit" });
  if (result.status !== 0) failed = true;

  const source = readFileSync(file, "utf8");
  const imports = /\b(?:import|export)\s+(?:[^;\n]*?\sfrom\s+)?["']([^"']+)["']|\bimport\s*\(\s*["']([^"']+)["']\s*\)/g;
  for (const match of source.matchAll(imports)) {
    const specifier = match[1] || match[2];
    let target = null;
    if (specifier.startsWith("/assets/js/")) {
      target = join("ui", "js", specifier.slice("/assets/js/".length));
    } else if (specifier.startsWith("/pages-assets/js/")) {
      target = join("ui", "js", specifier.slice("/pages-assets/js/".length));
    } else if (specifier.startsWith(".")) {
      target = resolve(dirname(file), specifier);
    }
    if (target && !existsSync(target)) {
      console.error(`${file}: unresolved local import "${specifier}" (expected ${target})`);
      failed = true;
    }
  }
}

if (failed) process.exit(1);
console.log(`Validated syntax and local imports in ${files.length} UI JavaScript files.`);
