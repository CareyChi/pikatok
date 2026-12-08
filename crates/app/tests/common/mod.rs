use std::path::Path;

/// 以仓库中的内置插件与价格数据初始化进程级资源。
pub fn init_resources() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    app::resources::init(
        &root.join("../../plugins"),
        &root.join("../pricing/data/prices.json"),
    )
    .expect("读取仓库内置资源");
}
