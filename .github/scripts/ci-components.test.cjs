const assert = require('node:assert/strict');
const { test } = require('node:test');
const { touchesApp, touchesCi, isDoc } = require('./ci-components.cjs');

test('app 改动：crates、plugins、根 Cargo 文件与工具链文件', () => {
  for (const file of ['crates/app/src/main.rs', 'crates/pricing/data/prices.json', 'plugins/claude/plugin.toml', 'plugins/claude/samples/session.jsonl', 'plugins/codex/manifest.json', 'Cargo.toml', 'Cargo.lock', 'rust-toolchain.toml']) {
    assert.equal(touchesApp(file), true, file);
  }
});

test('文档、CI 与无关文件不算 app 改动', () => {
  for (const file of ['docs/architecture.md', 'README.md', 'crates/app/README.md', 'plugins/README.md', 'plugins-extra/a.toml', '.github/workflows/ci.yml', '.gitignore', 'LICENSE', 'sub/Cargo.toml']) {
    assert.equal(touchesApp(file), false, file);
  }
});

test('CI 改动只算 .github 下的非文档文件', () => {
  assert.equal(touchesCi('.github/workflows/ci.yml'), true);
  assert.equal(touchesCi('.github/scripts/ci-select.cjs'), true);
  assert.equal(touchesCi('.github/README.md'), false);
  assert.equal(touchesCi('crates/app/src/main.rs'), false);
});

test('文档判定', () => {
  assert.equal(isDoc('docs/a.toml'), true);
  assert.equal(isDoc('x/y.md'), true);
  assert.equal(isDoc('crates/a.rs'), false);
});
