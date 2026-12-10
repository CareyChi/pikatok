const fs = require('node:fs');
const { execFileSync } = require('node:child_process');
const { APP_FILES } = require('./ci-components.cjs');

const SEMVER = /^\d+\.\d+\.\d+$/;
const TAG_PREFIX = 'v';

const compare = (a, b) => {
  const x = a.split('.').map(Number);
  const y = b.split('.').map(Number);
  return x[0] - y[0] || x[1] - y[1] || x[2] - y[2];
};

// 读取 TOML 指定表内的字符串键（只覆盖本仓库用到的简单写法：`key = "value"`）。
function readTomlString(text, table, key) {
  let current = '';
  const entry = new RegExp(String.raw`^\s*${key}\s*=\s*"([^"]*)"\s*(#.*)?$`);
  for (const line of text.split(/\r?\n/)) {
    const header = /^\s*\[([^\[\]]+)\]\s*(#.*)?$/.exec(line);
    if (header) {
      current = header[1].trim();
      continue;
    }
    if (current === table) {
      const match = entry.exec(line);
      if (match) return match[1];
    }
  }
  return undefined;
}

// 最近一次正式版（已发布、非预发布）的版本号；没有则返回 undefined。
function highestStable(releases) {
  return releases
    .filter((release) => !release.draft && !release.prerelease && release.published_at && release.tag_name.startsWith(TAG_PREFIX))
    .map((release) => release.tag_name.slice(TAG_PREFIX.length))
    .filter((value) => SEMVER.test(value))
    .sort((a, b) => compare(b, a))[0];
}

// 正式版：版本必须高于已发布的正式版，发布版本即 Cargo 版本。
// 开发版与 PR：取已发布正式版的下一个补丁号（Cargo 版本更高时取 Cargo 版本），附 +提交前 8 位。
function planRelease(mode, version, highest, sha) {
  if (mode === 'stable') {
    if (highest && compare(version, highest) <= 0) {
      throw new Error(`版本 ${version} 必须高于已发布的正式版 ${highest}`);
    }
    return version;
  }
  const [major, minor, patch] = (highest ?? version).split('.').map(Number);
  const next = `${major}.${minor}.${patch + 1}`;
  const base = highest && compare(version, next) > 0 ? version : next;
  return `${base}+${sha.slice(0, 8)}`;
}

// 发行目标：id 即资产名中的平台后缀，ext 为压缩格式。增删目标时，ci.yml 的 check 与 build 矩阵同步调整。
const TARGETS = [
  { id: 'windows-x64', ext: 'zip' },
  { id: 'windows-arm64', ext: 'zip' },
  { id: 'linux-x64', ext: 'tar.gz' },
  { id: 'linux-arm64', ext: 'tar.gz' },
];

// 开发版发布时返回完整发布版本（与标签去掉前缀 v 一致，含 +提交前 8 位）；正式版与不发布时返回空串。
function buildVersion(mode, release, releaseVersion) {
  return mode === 'dev' && release ? releaseVersion : '';
}

// 资产文件名里的版本：+ 换成 -，避免 GitHub 改写资产名使上传校验失败。
const assetVersion = (releaseVersion) => releaseVersion.replace('+', '-');

// 目标 id 到资产文件名的映射：pikatok-<版本>-<平台>.<扩展名>
function assetNames(releaseVersion) {
  return Object.fromEntries(TARGETS.map((t) => [t.id, `pikatok-${assetVersion(releaseVersion)}-${t.id}.${t.ext}`]));
}

function main() {
  const mode = process.env.MODE;
  const fail = (message) => {
    console.error(`::error::${message}`);
    process.exit(1);
  };
  if (process.env.SELECTION_ERROR) fail(process.env.SELECTION_ERROR);
  const missing = APP_FILES.filter((file) => !fs.existsSync(file));
  if (missing.length) fail(`文件不齐备：${missing.join('、')}`);

  // 工具链版本：工作流的 RUST_VERSION 必须与 rust-toolchain.toml 一致
  const channel = readTomlString(fs.readFileSync('rust-toolchain.toml', 'utf8'), 'toolchain', 'channel');
  if (channel !== process.env.RUST_VERSION) fail(`rust-toolchain.toml 的 channel（${channel}）与工作流 RUST_VERSION（${process.env.RUST_VERSION}）不一致`);

  // 版本来自根 Cargo.toml 的 [workspace.package] version，所有成员必须沿用同一版本
  const version = readTomlString(fs.readFileSync('Cargo.toml', 'utf8'), 'workspace.package', 'version');
  if (version === undefined || !SEMVER.test(version)) fail('根 Cargo.toml 的 [workspace.package] version 必须为 X.Y.Z');
  const metadata = JSON.parse(execFileSync('cargo', ['metadata', '--no-deps', '--format-version', '1'], { encoding: 'utf8', maxBuffer: 64 * 1024 * 1024 }));
  const wrong = metadata.packages.filter((pkg) => pkg.version !== version).map((pkg) => `${pkg.name} ${pkg.version}`);
  if (wrong.length) fail(`成员版本必须与 workspace 版本 ${version} 一致：${wrong.join('、')}`);
  const app = metadata.packages.find((pkg) => pkg.name === 'app');
  if (!app || !app.targets.some((target) => target.kind.includes('bin') && target.name === 'pikatok')) fail('缺少包 app 的二进制 pikatok');

  const gh = (args) => execFileSync('gh', args, { encoding: 'utf8', maxBuffer: 64 * 1024 * 1024 });
  const published = mode === 'pull_request' ? [] :
    gh(['api', '--paginate', '--jq', '.[] | {tag_name, draft, prerelease, published_at} | tojson | @base64', `repos/${process.env.GH_REPO}/releases`])
      .split('\n').filter(Boolean)
      .map((line) => JSON.parse(Buffer.from(line, 'base64').toString('utf8')));
  let releaseVersion;
  try {
    releaseVersion = planRelease(mode, version, highestStable(published), process.env.GITHUB_SHA);
  } catch (error) {
    fail(error.message);
  }
  const outputs = {
    release_version: releaseVersion,
    tag: TAG_PREFIX + releaseVersion,
    build_version: buildVersion(mode, process.env.RELEASE === 'true', releaseVersion),
    assets: JSON.stringify(assetNames(releaseVersion)),
  };
  const lines = Object.entries(outputs).map(([key, value]) => `${key}=${value}`);
  fs.appendFileSync(process.env.GITHUB_OUTPUT, lines.join('\n') + '\n');
  console.log(lines.join('\n'));
}

if (require.main === module) main();
module.exports = { TARGETS, assetNames, TAG_PREFIX, compare, readTomlString, highestStable, planRelease, buildVersion, assetVersion };
