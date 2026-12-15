#!/usr/bin/env node
import fs from "node:fs";
import path from "node:path";

const arg = process.argv[2] ?? "patch";
const root = process.cwd();
const pkgPath = path.join(root, "package.json");
const tauriConfPath = path.join(root, "src-tauri", "tauri.conf.json");
const cargoTomlPath = path.join(root, "src-tauri", "Cargo.toml");

const pkg = JSON.parse(fs.readFileSync(pkgPath, "utf8"));
const current = pkg.version;
const match = /^(\d+)\.(\d+)\.(\d+)$/.exec(current);
if (!match) {
  console.error(`Unsupported current version: ${current}`);
  process.exit(1);
}

let [major, minor, patch] = match.slice(1).map(Number);
let nextVersion;
if (arg === "patch") {
  nextVersion = `${major}.${minor}.${patch + 1}`;
} else if (arg === "minor") {
  nextVersion = `${major}.${minor + 1}.0`;
} else if (arg === "major") {
  nextVersion = `${major + 1}.0.0`;
} else if (/^\d+\.\d+\.\d+$/.test(arg)) {
  nextVersion = arg;
} else {
  console.error("Usage: node scripts/bump-version.mjs [patch|minor|major|X.Y.Z]");
  process.exit(1);
}

pkg.version = nextVersion;
fs.writeFileSync(pkgPath, `${JSON.stringify(pkg, null, 2)}\n`);

const tauriConf = JSON.parse(fs.readFileSync(tauriConfPath, "utf8"));
tauriConf.version = nextVersion;
fs.writeFileSync(tauriConfPath, `${JSON.stringify(tauriConf, null, 2)}\n`);

const cargoToml = fs.readFileSync(cargoTomlPath, "utf8");
const updatedCargo = cargoToml.replace(
  /^version\s*=\s*"[^"]+"/m,
  `version = "${nextVersion}"`,
);
fs.writeFileSync(cargoTomlPath, updatedCargo);

console.log(`Bumped version: ${current} -> ${nextVersion}`);
console.log("Updated package.json, src-tauri/tauri.conf.json, src-tauri/Cargo.toml");
