#!/usr/bin/env node
// Starts the NeuroTrack program that ships in this package.
const { spawn } = require("node:child_process");
const { existsSync } = require("node:fs");
const { join } = require("node:path");

const exe = join(__dirname, "..", "vendor", `${process.platform}-${process.arch}`, process.platform === "win32" ? "neurotrack.exe" : "neurotrack");
if (!existsSync(exe)) {
  console.error(`NeuroTrack does not support ${process.platform} ${process.arch} yet. It runs on 64-bit Windows for now.`);
  process.exit(1);
}
const child = spawn(exe, process.argv.slice(2), { stdio: "inherit", windowsHide: false });
// Ctrl+C reaches the program too. Wait so it can save the last minute.
process.on("SIGINT", () => {});
process.on("SIGTERM", () => child.kill());
child.on("error", (e) => { console.error(e.message); process.exit(1); });
child.on("exit", (code) => process.exit(code ?? 1));
