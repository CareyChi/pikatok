//! 插件图标（ui.md §2.4）：按插件标识取插件清单里的图标。
//!
//! 图标由清单的 `icon` 字段给出（PNG 的 base64），解码后按插件标识缓存；
//! 插件重新加载后缓存作废，下次取图时重新读清单。

use std::{collections::HashMap, path::PathBuf, rc::Rc, sync::Mutex};

use plugin::{PluginIconRgba, decode_icon};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

use super::main_window::{plugin_meta::read_plugin_manifests, ui::PluginIcons};

/// 插件图标缓存：清单里的图标来源与解码后的图像都按插件标识存放。
pub struct PluginIconCache {
    data_dir: PathBuf,
    cache: Mutex<Cache>,
}

#[derive(Default)]
struct Cache {
    /// 图片和着色标志来自同一份清单；`None` 表示还没读过清单。
    sources: Option<HashMap<String, IconSource>>,
    /// 解码后的图像。
    images: HashMap<String, Image>,
}

struct IconSource {
    base64: String,
    monochrome: bool,
}

impl PluginIconCache {
    /// 缓存的数据目录；用户插件的清单从该目录下的 `plugins` 读取。
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            cache: Mutex::new(Cache::default()),
        }
    }

    /// 插件重新加载后作废缓存：清单与已解码的图像都重新读取。
    pub fn invalidate(&self) {
        let mut cache = self.cache.lock().expect("插件图标缓存锁已损坏");
        cache.sources = None;
        cache.images.clear();
    }

    fn source<'a>(&self, cache: &'a mut Cache, id: &str) -> Option<&'a IconSource> {
        if cache.sources.is_none() {
            // 清单读失败时不记入缓存，下次取图时重读。
            match read_plugin_manifests(&self.data_dir) {
                Ok(manifests) => {
                    cache.sources = Some(
                        manifests
                            .into_iter()
                            .filter_map(|(id, manifest)| {
                                Some((
                                    id,
                                    IconSource {
                                        base64: manifest.plugin.icon?,
                                        monochrome: manifest.plugin.icon_monochrome,
                                    },
                                ))
                            })
                            .collect(),
                    );
                }
                Err(error) => {
                    eprintln!("读取插件清单失败，插件图标不可用：{error}");
                }
            }
        }
        cache.sources.as_ref()?.get(id)
    }

    /// 按插件标识查询是否跟随主题文字色；未知插件和无图标的插件返回 false。
    pub fn is_monochrome(&self, id: &str) -> bool {
        let mut cache = self.cache.lock().expect("插件图标缓存锁已损坏");
        self.source(&mut cache, id).is_some_and(|s| s.monochrome)
    }

    /// 按插件标识取图标；插件没有图标时返回空图。
    pub fn image(&self, id: &str) -> Image {
        let mut cache = self.cache.lock().expect("插件图标缓存锁已损坏");
        if let Some(image) = cache.images.get(id) {
            return image.clone();
        }
        let Some(source) = self.source(&mut cache, id) else {
            return Image::default();
        };
        match decode_icon(&source.base64) {
            Ok(decoded) => {
                let image = to_image(&decoded);
                cache.images.insert(id.to_owned(), image.clone());
                image
            }
            Err(error) => {
                eprintln!("解码插件 {id} 的图标失败：{error}");
                Image::default()
            }
        }
    }
}

/// 解码后的 RGBA8 像素（非预乘）转成图像。
fn to_image(decoded: &PluginIconRgba) -> Image {
    let size = decoded.size;
    let buffer = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&decoded.rgba, size, size);
    Image::from_rgba8(buffer)
}

/// 插件重新加载后作废缓存并递增修订号，界面据此重新取图。
pub fn invalidate(icons: &PluginIcons<'_>, cache: &PluginIconCache) {
    cache.invalidate();
    icons.set_revision(icons.get_revision() + 1);
}

/// 把取图回调接到全局单例上；重复调用会重装回调，界面据此重新取图。
pub fn attach(icons: &PluginIcons<'_>, cache: Rc<PluginIconCache>) {
    let icon_cache = Rc::clone(&cache);
    icons.on_icon(move |id| icon_cache.image(id.as_str()));
    icons.on_monochrome(move |id| cache.is_monochrome(id.as_str()));
}
