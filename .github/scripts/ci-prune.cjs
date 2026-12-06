const { execFileSync, spawnSync } = require('node:child_process');
const { touchesApp } = require('./ci-components.cjs');

const LIMIT = 5;
const MARKER = /^<!-- pikatok-rollback: (\S+) -->\r?$/m;
const STABLE_TAG = /^v\d+\.\d+\.\d+$/;
const DEV_TAG = /^v\d+\.\d+\.\d+\+[0-9a-f]+$/;

function newestFirst(a, b) {
  return b.published_at.localeCompare(a.published_at) || b.id - a.id;
}

function createGit(cwd = process.cwd()) {
  const run = (...args) => execFileSync('git', args, { cwd, encoding: 'utf8' }).trim();
  return {
    resolve(tag) {
      return run('rev-parse', '--verify', 'refs/tags/' + tag + '^{commit}');
    },
    isAncestor(ancestor, descendant) {
      const result = spawnSync('git', ['merge-base', '--is-ancestor', ancestor, descendant], { cwd, encoding: 'utf8' });
      if (result.status === 0) return true;
      if (result.status === 1) return false;
      throw new Error('git merge-base 失败：' + (result.error?.message ?? result.stderr.trim()));
    },
    distance(ancestor, descendant) {
      return Number(run('rev-list', '--count', ancestor + '..' + descendant));
    },
    changed(left, right) {
      return execFileSync('git', ['diff', '--no-renames', '--name-only', '-z', left, right], { cwd, encoding: 'utf8' })
        .split('\0').some(touchesApp);
    },
  };
}

function planPrune(releases, git) {
  const published = releases.filter((release) => !release.draft && release.published_at).sort(newestFirst);
  const stable = published.find((release) => !release.prerelease && STABLE_TAG.test(release.tag_name));
  const dev = published.filter((release) => release.prerelease && DEV_TAG.test(release.tag_name));

  const result = (keep, rollbackTag = null, body = null) => ({
    stable,
    rollbackTag,
    body,
    keep,
    victims: dev.filter((release) => !keep.includes(release)),
  });

  if (!stable) return result(dev.slice(0, LIMIT));

  const stableCommit = git.resolve(stable.tag_name);
  const previous = [];
  const active = [];
  for (const release of dev) {
    const commit = git.resolve(release.tag_name);
    if (commit === stableCommit) continue;
    if (git.isAncestor(commit, stableCommit)) {
      if (git.changed(commit, stableCommit)) previous.push({ release, commit });
    } else if (git.isAncestor(stableCommit, commit)) {
      if (git.changed(stableCommit, commit)) active.push(release);
    } else {
      throw new Error('预发布与正式版提交历史分叉，不执行清理：' + release.tag_name);
    }
  }

  const notes = stable.body ?? '';
  const marker = MARKER.exec(notes)?.[1];
  let rollbackTag = marker;
  let body = null;
  if (marker === undefined) {
    // 以实际提交距离而非发布先后选择回退版本，距离相同时取较晚发布者。
    previous.sort((a, b) =>
      git.distance(a.commit, stableCommit) - git.distance(b.commit, stableCommit)
      || newestFirst(a.release, b.release));
    rollbackTag = previous[0]?.release.tag_name ?? 'none';
    body = notes.trimEnd() + '\n\n<!-- pikatok-rollback: ' + rollbackTag + ' -->\n';
  } else if (marker !== 'none' && !DEV_TAG.test(marker)) {
    throw new Error('正式版回退标签不是有效的开发版标签：' + marker);
  }

  const rollback = previous.find(({ release }) => release.tag_name === rollbackTag)?.release;
  if (dev.some((release) => release.tag_name === rollbackTag) && !rollback) {
    throw new Error('已记录的回退版本不再是正式版之前的有效版本：' + rollbackTag);
  }
  const keep = rollback ? [rollback, ...active.slice(0, LIMIT - 1)] : active.slice(0, LIMIT);
  return result(keep, rollbackTag, body);
}

function main() {
  const repo = 'repos/' + process.env.GH_REPO;
  const gh = (...args) => execFileSync('gh', args, { encoding: 'utf8' });
  const releases = gh('api', '--paginate', '--jq',
    '.[] | {id, tag_name, prerelease, draft, published_at, body} | tojson | @base64', repo + '/releases')
    .split('\n').filter(Boolean).map((line) => JSON.parse(Buffer.from(line, 'base64').toString('utf8')));
  const plan = planPrune(releases, createGit());

  // 先保存回退标记，再删除旧资产；再次运行时沿用同一标记。
  if (plan.body !== null) {
    gh('api', '-X', 'PATCH', repo + '/releases/' + plan.stable.id, '-f', 'body=' + plan.body);
  }
  if (plan.rollbackTag && plan.rollbackTag !== 'none' && !plan.keep.some((release) => release.tag_name === plan.rollbackTag)) {
    console.log('::warning::已记录的回退发布不存在：' + plan.rollbackTag);
  }
  console.log('保留预发布：' + (plan.keep.map((release) => release.tag_name).join('、') || '无'));
  for (const release of plan.victims) {
    console.log('::notice::删除旧开发版预发布 ' + release.tag_name + '（id ' + release.id + '）');
    gh('api', '-X', 'DELETE', repo + '/releases/' + release.id);
    gh('api', '-X', 'DELETE', repo + '/git/refs/tags/' + encodeURIComponent(release.tag_name));
  }
}

if (require.main === module) main();
module.exports = { createGit, planPrune };
