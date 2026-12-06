const fs = require('node:fs');
const { execFileSync, spawnSync } = require('node:child_process');
const { APP_FILES, isDoc, touchesApp, touchesCi } = require('./ci-components.cjs');

const TAG_RE = /^v\d+\.\d+\.\d+(\+[0-9a-f]+)?$/i;
// app 的专属文件：存在即视为已开始；APP_FILES 全部存在才算齐备。
const OWN = ['Cargo.toml'];

const fail = (msg) => {
  console.log(`::error::${msg}`);
  process.exit(1);
};

// git merge-base --is-ancestor：0 为是祖先，1 为不是，其他退出码原样报错
const isAncestor = (ancestor, descendant) => {
  const r = spawnSync('git', ['merge-base', '--is-ancestor', ancestor, descendant], { encoding: 'utf8' });
  if (r.status === 0) return true;
  if (r.status === 1) return false;
  throw new Error(`git merge-base 失败（退出码 ${r.status}）：${(r.stderr || '').trim()}`);
};

const mode = process.env.MODE;
const head = process.env.GITHUB_SHA;
if (mode === 'stable' && process.env.INPUT_RELEASE !== 'true') fail('正式版未勾选发布');

// 齐备状态：ready（全部所需文件存在）、partial（已开始但不齐备）、absent（全部专属文件缺失）
const missing = APP_FILES.filter((f) => !fs.existsSync(f));
const started = OWN.some((f) => fs.existsSync(f));
const state = missing.length === 0 ? 'ready' : started ? 'partial' : 'absent';

// 开发版：改动基线取最近一次已发布版本（开发版或正式版）的标签所指提交；从未发布过视为有改动
const eventBase = mode === 'pull_request' ? process.env.PR_BASE : process.env.PUSH_BEFORE;
const paths = mode === 'stable' ? [] : execFileSync('git', eventBase && !/^0+$/.test(eventBase)
  ? ['-c', 'core.quotePath=false', 'diff', '--no-renames', '--name-only', eventBase, head]
  : ['-c', 'core.quotePath=false', 'ls-tree', '-r', '--name-only', head], { encoding: 'utf8' })
  .split('\n').filter((p) => p && !isDoc(p));
const ciChanged = paths.some(touchesCi);
let touched = false;
let error = '';
if (mode === 'pull_request') touched = paths.some(touchesApp);
if (mode === 'dev' && state !== 'absent') {
  try {
    const releases = fs.readFileSync(process.env.RELEASES_FILE, 'utf8').split('\n').filter((l) => l !== '')
      .map((l) => JSON.parse(Buffer.from(l, 'base64').toString('utf8')));
    const last = releases
      .filter((r) => !r.draft && r.published_at && TAG_RE.test(r.tag_name))
      .sort((a, b) => (a.published_at < b.published_at ? 1 : a.published_at > b.published_at ? -1 : 0))[0];
    if (last === undefined) {
      touched = true;
      console.log('::notice::app 从未发布，视为有改动');
    } else {
      // 以标签解析提交：网页手工发布时 target_commitish 可能是分支名；标签解析失败由 git 直接报错
      const base = execFileSync('git', ['rev-parse', '--verify', `${last.tag_name}^{commit}`], { encoding: 'utf8' }).trim();
      if (isAncestor(base, head)) {
        // --no-renames：移出 app 目录的重命名按删除加新增计入；docs/ 与 *.md 不计入改动
        const names = execFileSync('git', ['-c', 'core.quotePath=false', 'diff', '--no-renames', '--name-only', base, head], { encoding: 'utf8' })
          .split('\n')
          .filter((p) => p !== '' && !isDoc(p));
        touched = names.some(touchesApp);
        console.log(`app 改动基线 ${base}（${last.tag_name}），参与判定的改动 ${names.length} 个，触发：${touched}`);
      } else if (isAncestor(head, base)) {
        // 当前提交是基线的祖先：较旧的运行晚执行，改动已由更新的基线发布，跳过
        console.log(`::notice::app：当前提交 ${head} 是基线 ${last.tag_name}（${base}）的祖先（较旧的运行晚执行），跳过`);
      } else {
        throw new Error(`app 改动基线 ${last.tag_name}（${base}）与当前提交 ${head} 互不为祖先（历史被改写），无法计算改动`);
      }
    }
  } catch (e) {
    error = String(e.message).replace(/\s+/g, ' ');
    console.log(`::warning::app 改动检测失败：${error}`);
  }
  if (!touched) console.log('::notice::本次推送没有需要发版的 app 改动');
}

// 仓库尚无 Cargo.toml 等文件（仅文档或 CI 配置）：非正式版不构建、不发版；正式版仍进入版本检查并因文件不齐备而失败。
let build = false;
let release = false;
if (state === 'absent' && mode !== 'stable') {
  console.log('::notice::app 尚未开始，不构建、不发版');
} else {
  build = mode === 'stable' ? true : touched || ciChanged || Boolean(error);
  release = build && !error && (mode === 'stable' || (mode === 'dev' && touched));
}
const lines = [`error=${error}`, `release=${release}`, `build=${build}`];
fs.appendFileSync(process.env.GITHUB_OUTPUT, lines.map((l) => `${l}\n`).join(''));
console.log(lines.join('\n'));
