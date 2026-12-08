// 唯一组件 app（整个 Rust workspace，含随发行包分发的 plugins/）的改动判定。docs/ 与 *.md 不算改动。
const APP_FILES = ['Cargo.toml', 'Cargo.lock', 'rust-toolchain.toml'];

function isDoc(path) {
  return path.startsWith('docs/') || path.endsWith('.md');
}

// 影响 app 产物的改动：触发检查、构建与开发版发布。
function touchesApp(path) {
  if (isDoc(path)) return false;
  return path.startsWith('crates/') || path.startsWith('plugins/') || APP_FILES.includes(path);
}

// CI 自身的改动：触发检查与构建验证，但不发布未改动的 app。
function touchesCi(path) {
  return !isDoc(path) && path.startsWith('.github/');
}

module.exports = { APP_FILES, isDoc, touchesApp, touchesCi };
