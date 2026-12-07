// 生成样本库（虚构数据）：node plugins/zcode/fixtures/build.mjs
// 每个用例按 schema.sql 建表，再依次执行 data.sql（增量用例按 step-N 顺序累加），
// 结果写入各步的 root/db.sqlite。需要 Node 22.5 以上的内置 node:sqlite。
// 库保持默认的回滚日志模式：WAL 模式的单文件库在没有 -shm 时无法被只读打开。
import { DatabaseSync } from "node:sqlite";
import { mkdirSync, readFileSync, readdirSync, rmSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const fixtures = dirname(fileURLToPath(import.meta.url));
const schema = readFileSync(join(fixtures, "schema.sql"), "utf8");
const cases = join(fixtures, "usage");

function build(target, scripts) {
  const root = join(target, "root");
  mkdirSync(root, { recursive: true });
  const file = join(root, "db.sqlite");
  for (const name of ["", "-wal", "-shm", "-journal"]) rmSync(file + name, { force: true });
  const db = new DatabaseSync(file);
  db.exec(schema);
  for (const script of scripts) db.exec(readFileSync(script, "utf8"));
  db.close();
}

for (const name of readdirSync(cases)) {
  const dir = join(cases, name);
  const steps = readdirSync(dir)
    .filter((entry) => /^step-\d+$/.test(entry))
    .sort((a, b) => Number(a.slice(5)) - Number(b.slice(5)));
  if (steps.length === 0) {
    build(dir, [join(dir, "data.sql")]);
    continue;
  }
  const scripts = [];
  for (const step of steps) {
    scripts.push(join(dir, step, "data.sql"));
    build(join(dir, step), scripts);
  }
}
console.log("done");
