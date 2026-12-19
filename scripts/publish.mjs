// Publish the signed APK from the commit already on Vista-app's main branch.
//   node scripts/publish.mjs 0.6.1 notes.md
import { spawnSync } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";

const REPO = "OctaBn/Vista-app";
const root = join(import.meta.dirname, "..");
const [version, notes] = process.argv.slice(2);
const fail = (msg) => {
  console.error(msg);
  process.exit(1);
};
function run(cmd, args, inherit = false) {
  const result = spawnSync(cmd, args, { cwd: root, encoding: "utf8", stdio: inherit ? "inherit" : "pipe" });
  if (result.status !== 0) fail(result.error?.message || result.stderr?.trim() || `${cmd} ${args.join(" ")} failed.`);
  return result.stdout?.trim();
}

if (!/^\d+\.\d+\.\d+$/.test(version ?? "") || !notes) fail("Usage: node scripts/publish.mjs <version> <notes.md>");
if (!existsSync(notes)) fail(`No notes file at ${notes}.`);
const conf = JSON.parse(readFileSync(join(root, "src-tauri", "tauri.conf.json"), "utf8")).version;
if (conf !== version) fail(`The app's version is ${conf}, not ${version}. Run scripts/release.mjs ${version} first.`);
const apk = join(root, `Vista-${version}.apk`);
if (!existsSync(apk)) fail(`No ${apk}. Run scripts/release.mjs ${version} first.`);
if (run("git", ["status", "--porcelain", "--untracked-files=no"])) fail("Commit the changes before publishing.");
const head = run("git", ["rev-parse", "HEAD"]);
const main = run("gh", ["api", `repos/${REPO}/commits/main`, "--jq", ".sha"]);
if (head !== main) fail(`Publish from the commit on ${REPO}'s main branch.`);

run("gh", ["release", "create", `v${version}`, apk, "-R", REPO, "--target", head,
  "--title", `Vista ${version}`, "--notes-file", notes], true);
