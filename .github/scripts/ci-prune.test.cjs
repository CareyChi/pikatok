const assert = require('node:assert/strict');
const { test } = require('node:test');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { execFileSync } = require('node:child_process');
const { createGit, planPrune } = require('./ci-prune.cjs');

const time = (order) => new Date(Date.UTC(2026, 0, 1) + order * 1000).toISOString();
function pre(id, commit, options = {}) {
  return {
    id,
    tag_name: 'v0.1.2+' + id.toString(16).padStart(8, '0'),
    commit,
    draft: false,
    prerelease: true,
    published_at: time(id),
    ...options,
  };
}
function stable(id, commit, version = '0.1.2', body = '正式版说明') {
  return { id, tag_name: 'v' + version, commit, draft: false, prerelease: false, published_at: time(id), body };
}
function gitFor(releases, source = (commit) => commit) {
  const commits = new Map(releases.map((release) => [release.tag_name, release.commit]));
  return {
    resolve: (tag) => {
      assert.ok(commits.has(tag));
      return commits.get(tag);
    },
    isAncestor: (left, right) => left <= right,
    distance: (left, right) => right - left,
    changed: (left, right) => source(left) !== source(right),
  };
}
function plan(releases, source) {
  return planPrune(releases, gitFor(releases, source));
}
const ids = (releases) => releases.map((release) => release.id).sort((a, b) => a - b);

test('未发布正式版时仅保留最新五个，草稿与非项目标签不受影响', () => {
  const devs = Array.from({ length: 8 }, (_, i) => pre(i + 1, i + 1));
  const draft = pre(40, 10, { draft: true });
  const unrelated = pre(41, 11, { tag_name: 'preview-2026' });
  const otherPrefix = pre(42, 12, { tag_name: 'agent-v0.1.2+0000002a' });
  const result = plan([...devs, draft, unrelated, otherPrefix]);
  assert.deepEqual(ids(result.keep), [4, 5, 6, 7, 8]);
  assert.deepEqual(ids(result.victims), [1, 2, 3]);
  assert.equal(result.body, null);
});

test('正式版与最新开发版同一提交时，保留倒数第二个开发版', () => {
  const releases = [...Array.from({ length: 5 }, (_, i) => pre(i + 1, i + 1)), stable(10, 5)];
  const result = plan(releases);
  assert.deepEqual(ids(result.keep), [4]);
  assert.deepEqual(ids(result.victims), [1, 2, 3, 5]);
  assert.equal(result.rollbackTag, releases[3].tag_name);
  assert.equal(result.body, '正式版说明\n\n<!-- pikatok-rollback: ' + releases[3].tag_name + ' -->\n');
});

test('正式版在最新开发版后仅修改无关文件时，仍跳过相同代码', () => {
  const releases = [pre(1, 1), pre(2, 2), pre(3, 3), stable(10, 4)];
  const result = plan(releases, (commit) => Math.min(commit, 3));
  assert.deepEqual(ids(result.keep), [2]);
  assert.deepEqual(ids(result.victims), [1, 3]);
});

test('较早提交晚发布时，回退依据提交距离而非发布时间', () => {
  const releases = [pre(1, 4), pre(2, 2), pre(3, 5), stable(10, 5)];
  const result = plan(releases);
  assert.deepEqual(ids(result.keep), [1]);
  assert.deepEqual(ids(result.victims), [2, 3]);
});

test('新开发周期保护回退版本，剩余四个名额保留最新版本', () => {
  const rollback = pre(4, 4);
  const formal = stable(10, 5, '0.1.2', '正式版说明\n\n<!-- pikatok-rollback: ' + rollback.tag_name + ' -->\n');
  const newer = Array.from({ length: 6 }, (_, i) => pre(i + 11, i + 6));
  const result = plan([rollback, formal, ...newer]);
  assert.deepEqual(ids(result.keep), [4, 13, 14, 15, 16]);
  assert.deepEqual(ids(result.victims), [11, 12]);
  assert.equal(result.body, null);
});

test('重跑及迟到的旧开发版不能替换已记录的回退版本', () => {
  const rollback = pre(3, 3);
  const formal = stable(10, 5);
  const first = plan([rollback, formal, pre(5, 5)]);
  formal.body = first.body;
  const result = plan([rollback, formal, pre(12, 4), pre(13, 5)]);
  assert.deepEqual(ids(result.keep), [3]);
  assert.deepEqual(ids(result.victims), [12, 13]);
  assert.equal(result.body, null);
});

test('正式版并非最新开发提交时，保留真正的回退版本及后续开发版本', () => {
  const releases = [pre(1, 1), pre(2, 2), pre(3, 3), pre(4, 4), pre(5, 5), stable(10, 3)];
  const result = plan(releases);
  assert.deepEqual(ids(result.keep), [2, 4, 5]);
  assert.deepEqual(ids(result.victims), [1, 3]);
});

test('下一个正式版重新选择回退版本，旧保护解除', () => {
  const old = pre(2, 2);
  const first = stable(10, 3, '0.1.2', '<!-- pikatok-rollback: ' + old.tag_name + ' -->');
  const latest = stable(20, 6, '0.1.3');
  const result = plan([old, first, pre(11, 4), pre(12, 5), pre(13, 6), latest]);
  assert.deepEqual(ids(result.keep), [12]);
  assert.deepEqual(ids(result.victims), [2, 11, 13]);
  assert.equal(result.stable.id, 20);
});

test('不存在更早的有效开发版时不把相同代码伪装成回退版本', () => {
  const latest = stable(10, 5);
  const result = plan([pre(5, 5), latest]);
  assert.equal(result.rollbackTag, 'none');
  assert.equal(result.keep.length, 0);
  assert.deepEqual(ids(result.victims), [5]);
  latest.body = result.body;
  const newer = Array.from({ length: 6 }, (_, i) => pre(i + 11, i + 6));
  const next = plan([latest, pre(6, 4), ...newer]);
  assert.deepEqual(ids(next.keep), [12, 13, 14, 15, 16]);
  assert.deepEqual(ids(next.victims), [6, 11]);
  assert.equal(next.body, null);
});

test('失败后未公开的正式版草稿不会改变原有保留周期', () => {
  const releases = Array.from({ length: 6 }, (_, i) => pre(i + 1, i + 1));
  releases.push({ ...stable(10, 6), draft: true });
  const result = plan(releases);
  assert.equal(result.stable, undefined);
  assert.deepEqual(ids(result.keep), [2, 3, 4, 5, 6]);
});

test('人工删除回退发布后仍保留原标记，不把迟到版本替换为回退版本', () => {
  const rollback = pre(2, 2);
  const formal = stable(10, 3, '0.1.2', '<!-- pikatok-rollback: ' + rollback.tag_name + ' -->');
  const result = plan([formal, pre(11, 2), pre(12, 4)]);
  assert.equal(result.rollbackTag, rollback.tag_name);
  assert.equal(result.body, null);
  assert.deepEqual(ids(result.keep), [12]);
  assert.deepEqual(ids(result.victims), [11]);
});

test('历史分叉时拒绝删除发布', () => {
  const releases = [pre(1, 1), stable(10, 5)];
  const git = gitFor(releases);
  git.isAncestor = () => false;
  assert.throws(() => planPrune(releases, git), /历史分叉/);
});

test('回退标记必须是开发版标签', () => {
  const releases = [pre(1, 1), stable(10, 5, '0.1.2', '<!-- pikatok-rollback: agent-v0.1.2+00000001 -->')];
  assert.throws(() => plan(releases), /不是有效的开发版标签/);
});

test('真实 Git 提交和标签：app 文件、CI 文件、文档及提交距离', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'pikatok-prune-'));
  const git = (...args) => execFileSync('git', args, { cwd: dir, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] }).trim();
  const commit = (file, content) => {
    const target = path.join(dir, file);
    fs.mkdirSync(path.dirname(target), { recursive: true });
    fs.writeFileSync(target, content);
    git('add', '--', file);
    git('commit', '-m', 'fixture');
    return git('rev-parse', 'HEAD');
  };
  try {
    git('init');
    git('config', 'user.name', 'Fixture');
    git('config', 'user.email', 'fixture@example.com');
    const first = commit('crates/app/main.rs', 'first');
    const second = commit('crates/app/main.rs', 'second');
    const third = commit('.github/workflows/ci.yml', 'ci change');
    const fourth = commit('Cargo.toml', '[workspace]');
    const fifth = commit('docs/notes.md', 'documentation');
    const releases = [pre(1, first), pre(2, second), pre(3, third), pre(4, fourth), stable(10, fifth)];
    for (const release of releases) git('tag', release.tag_name, release.commit);
    const adapter = createGit(dir);
    assert.equal(adapter.resolve(releases[0].tag_name), first);
    assert.equal(adapter.isAncestor(second, fifth), true);
    assert.equal(adapter.isAncestor(fifth, second), false);
    assert.equal(adapter.distance(second, fifth), 3);
    assert.equal(adapter.changed(first, second), true);
    assert.equal(adapter.changed(second, third), false);
    assert.equal(adapter.changed(third, fourth), true);
    assert.equal(adapter.changed(fourth, fifth), false);
    const result = planPrune(releases, adapter);
    assert.deepEqual(ids(result.keep), [3]);
    assert.deepEqual(ids(result.victims), [1, 2, 4]);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});
