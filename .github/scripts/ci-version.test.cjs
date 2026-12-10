const assert = require('node:assert/strict');
const { test } = require('node:test');
const { TARGETS, readTomlString, highestStable, planRelease, buildVersion, assetVersion, assetNames } = require('./ci-version.cjs');

const SHA = '0123456789abcdef0123456789abcdef01234567';
const release = (tag_name, options = {}) => ({ tag_name, draft: false, prerelease: false, published_at: '2026-01-01T00:00:00Z', ...options });

test('读取 [workspace.package] version，忽略其他表与注释', () => {
  const text = [
    '[workspace]',
    'members = ["crates/*"]',
    'version = "9.9.9"',
    '',
    '[workspace.package]  # 共享元数据',
    'edition = "2024"',
    'version = "1.2.3" # 版本',
    '',
    '[workspace.dependencies]',
    'version = "7.7.7"',
  ].join('\r\n');
  assert.equal(readTomlString(text, 'workspace.package', 'version'), '1.2.3');
  assert.equal(readTomlString('[workspace.package]\nedition = "2024"\n', 'workspace.package', 'version'), undefined);
  assert.equal(readTomlString('[package]\nversion = "1.0.0"\n', 'workspace.package', 'version'), undefined);
});

test('读取 rust-toolchain.toml 的 channel', () => {
  assert.equal(readTomlString('[toolchain]\nchannel = "1.100.1"\ncomponents = ["rustfmt", "clippy"]\n', 'toolchain', 'channel'), '1.100.1');
});

test('最近正式版：忽略草稿、预发布、未发布与非项目标签，按版本号而非发布时间排序', () => {
  const releases = [
    release('v0.2.0', { published_at: '2026-01-01T00:00:00Z' }),
    release('v0.10.0', { published_at: '2025-01-01T00:00:00Z' }),
    release('v0.11.0', { draft: true }),
    release('v0.12.0', { prerelease: true }),
    release('v0.13.0', { published_at: null }),
    release('v0.14.0+abcdef12'),
    release('agent-v0.15.0'),
  ];
  assert.equal(highestStable(releases), '0.10.0');
  assert.equal(highestStable([]), undefined);
});

test('正式版：版本必须高于已发布的正式版，发布版本即 Cargo 版本', () => {
  assert.equal(planRelease('stable', '0.1.0', undefined, SHA), '0.1.0');
  assert.equal(planRelease('stable', '0.2.0', '0.1.9', SHA), '0.2.0');
  assert.throws(() => planRelease('stable', '0.1.9', '0.1.9', SHA), /必须高于/);
  assert.throws(() => planRelease('stable', '0.1.8', '0.1.9', SHA), /必须高于/);
});

test('开发版：下一个补丁号加提交前 8 位；Cargo 版本更高时取 Cargo 版本', () => {
  assert.equal(planRelease('dev', '0.1.0', undefined, SHA), '0.1.1+01234567');
  assert.equal(planRelease('dev', '0.1.0', '0.1.0', SHA), '0.1.1+01234567');
  assert.equal(planRelease('dev', '0.1.1', '0.1.0', SHA), '0.1.1+01234567');
  assert.equal(planRelease('dev', '0.2.0', '0.1.0', SHA), '0.2.0+01234567');
  assert.equal(planRelease('pull_request', '0.1.0', undefined, SHA), '0.1.1+01234567');
});

test('构建版本：仅开发版发布返回与标签一致的完整版本，正式版与不发布为空', () => {
  const devRelease = planRelease('dev', '0.1.0', undefined, SHA);
  assert.equal(devRelease, '0.1.1+01234567');
  assert.equal(buildVersion('dev', true, devRelease), '0.1.1+01234567');
  assert.equal(buildVersion('dev', false, devRelease), '');
  assert.equal(buildVersion('stable', true, '0.2.0'), '');
  assert.equal(buildVersion('pull_request', false, devRelease), '');
});

test('资产文件名里的版本不含 +', () => {
  assert.equal(assetVersion('0.2.0'), '0.2.0');
  assert.equal(assetVersion('0.1.1+01234567'), '0.1.1-01234567');
});

test('四个发行目标，资产名为 pikatok-<版本>-<平台>.<扩展名>', () => {
  assert.equal(TARGETS.length, 4);
  assert.deepEqual(assetNames('0.2.0'), {
    'windows-x64': 'pikatok-0.2.0-windows-x64.zip',
    'windows-arm64': 'pikatok-0.2.0-windows-arm64.zip',
    'linux-x64': 'pikatok-0.2.0-linux-x64.tar.gz',
    'linux-arm64': 'pikatok-0.2.0-linux-arm64.tar.gz',
  });
});

test('开发版资产名不含 +，四个名称互不相同', () => {
  const names = Object.values(assetNames('0.1.1+01234567'));
  assert.equal(new Set(names).size, 4);
  for (const name of names) {
    assert.equal(name.includes('+'), false, name);
    assert.match(name, /^pikatok-0.1.1-01234567-(windows|linux)-(x64|arm64).(zip|tar.gz)$/);
  }
});
