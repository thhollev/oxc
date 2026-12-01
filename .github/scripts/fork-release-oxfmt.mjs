// Fork-only (`fork_release_oxfmt.yml`): rename oxfmt and its binding packages to `@$SCOPE/…`,
// versioned by the tag `oxfmt-fork-v<version>`, built for the platforms the workflow builds.
/* eslint-disable no-console */
import fs from "node:fs";
import process from "node:process";

const { SCOPE: scope, TAG: tag, GITHUB_REPOSITORY: repository } = process.env;
const version = tag?.replace(/^oxfmt-fork-v/, "");
if (!scope || !version || version === tag) {
  throw new Error(`Expected SCOPE and a tag oxfmt-fork-v<version>, got SCOPE=${scope} TAG=${tag}`);
}

const targets = [
  "aarch64-apple-darwin",
  "x86_64-apple-darwin",
  "x86_64-unknown-linux-gnu",
  "aarch64-unknown-linux-gnu",
  "x86_64-unknown-linux-musl",
  "aarch64-unknown-linux-musl",
];
const bindingPackage = `@${scope}/oxfmt-binding`;

const readJson = (path) => JSON.parse(fs.readFileSync(path, "utf8"));
const writeJson = (path, json) => fs.writeFileSync(path, `${JSON.stringify(json, null, 2)}\n`);

const npmPackage = readJson("npm/oxfmt/package.json");
const upstreamVersion = npmPackage.version;
npmPackage.name = `@${scope}/oxfmt`;
npmPackage.version = version;
npmPackage.description = `${npmPackage.description} (fork of oxfmt ${upstreamVersion} with unmerged changes)`;
npmPackage.repository = {
  type: "git",
  url: `git+https://github.com/${repository}`,
  directory: "npm/oxfmt",
};
npmPackage.bugs = `https://github.com/${repository}/issues`;
npmPackage.napi = { ...npmPackage.napi, packageName: bindingPackage, targets };
writeJson("npm/oxfmt/package.json", npmPackage);

const appPackage = readJson("apps/oxfmt/package.json");
appPackage.napi = { ...appPackage.napi, packageName: bindingPackage, targets };
writeJson("apps/oxfmt/package.json", appPackage);

// The loader napi generated requires `@oxfmt/binding-<platform>` at the upstream version
const loaderPath = "apps/oxfmt/src-js/bindings.js";
const loader = fs
  .readFileSync(loaderPath, "utf8")
  .replaceAll("@oxfmt/binding-", `${bindingPackage}-`)
  .replaceAll(`'${upstreamVersion}'`, `'${version}'`)
  .replaceAll(`expected ${upstreamVersion} `, `expected ${version} `);
if (!loader.includes(`${bindingPackage}-darwin-arm64`)) {
  throw new Error(`${loaderPath} no longer names @oxfmt/binding-<platform>`);
}
fs.writeFileSync(loaderPath, loader);

console.log(
  `Releasing @${scope}/oxfmt@${version} (upstream ${upstreamVersion}) for ${targets.join(", ")}`,
);
