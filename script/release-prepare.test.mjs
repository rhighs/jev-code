import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { readFileSync } from "node:fs";
import test from "node:test";
import {
  bump,
  checkTag,
  isSemver,
  RELEASE_FILES,
  workspaceVersion,
} from "./release-prepare.mjs";

const sample = `[workspace.package]
version = "0.5.1"
rust-version = "1.93"

[workspace.dependencies]
jev-core = { path = "crates/jev-core", version = "0.5.1" }
tokio = { version = "1.45", features = ["rt"] }
`;

test("bump rewrites the workspace version and internal crates/ path deps only", () => {
  const out = bump(sample, "0.6.0");
  assert.equal(workspaceVersion(out), "0.6.0");
  assert.match(out, /jev-core = \{ path = "crates\/jev-core", version = "0\.6\.0" \}/);
  assert.match(out, /rust-version = "1\.93"/);
  assert.match(out, /tokio = \{ version = "1\.45"/);
});

test("checkTag verifies workspace version", () => {
  assert.deepEqual(checkTag("v0.5.2", "0.5.2"), []);
  const mismatch = checkTag("v0.6.0", "0.5.2");
  assert.equal(mismatch.length, 1);
  assert.match(mismatch[0], /workspace version 0\.5\.2/);
});

test("isSemver validates strict semver strings", () => {
  assert.ok(isSemver("0.5.2"));
  assert.ok(isSemver("1.0.0-rc.1"));
  for (const v of ["v0.5.2", "0.5", "latest", ""]) {
    assert.ok(!isSemver(v));
  }
});

test("workspaceVersion reads the real manifest", () => {
  const ver = workspaceVersion(readFileSync("Cargo.toml", "utf8"));
  assert.ok(isSemver(ver));
});

test("RELEASE_FILES tracks manifest and lockfile", () => {
  assert.deepEqual(RELEASE_FILES, ["Cargo.toml", "Cargo.lock"]);
});

test("--check-tag exit codes", () => {
  const cur = spawnSync("node", ["script/release-prepare.mjs", "--current"], {
    encoding: "utf8",
  }).stdout.trim();
  const run = (tag) =>
    spawnSync("node", ["script/release-prepare.mjs", "--check-tag", tag], {
      encoding: "utf8",
    });
  assert.equal(run(`v${cur}`).status, 0);
  const bad = run("v999.0.0");
  assert.equal(bad.status, 1);
  assert.match(bad.stderr, /v999\.0\.0/);
  assert.match(bad.stderr, new RegExp(cur.replaceAll(".", "\\.")));
});
