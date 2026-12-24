//! 一个账本视图的元数据。换代只替换句柄，不等待读取磁盘的后台线程。
//! 旧查询即使迟到，也只能填充它启动时持有的旧槽。

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

pub(super) struct MetadataCache<T> {
    slot: Arc<MetadataSlot<T>>,
    dirty: Arc<AtomicBool>,
}

impl<T> Default for MetadataCache<T> {
    fn default() -> Self {
        Self {
            slot: Arc::new(MetadataSlot(Mutex::new(None))),
            dirty: Arc::default(),
        }
    }
}

impl<T> MetadataCache<T> {
    pub(super) fn invalidation(&self) -> MetadataInvalidation {
        MetadataInvalidation(Arc::clone(&self.dirty))
    }

    /// 由界面线程在每次派发查询之前调用；同一代的并行查询只构建一次。
    pub(super) fn for_load(&mut self) -> Arc<MetadataSlot<T>> {
        if self.dirty.swap(false, Ordering::AcqRel) {
            self.slot = Arc::new(MetadataSlot(Mutex::new(None)));
        }
        Arc::clone(&self.slot)
    }
}

pub(super) struct MetadataInvalidation(Arc<AtomicBool>);

impl MetadataInvalidation {
    pub(super) fn mark(&self) {
        self.0.store(true, Ordering::Release);
    }
}

pub(super) struct MetadataSlot<T>(Mutex<Option<T>>);

impl<T: Clone> MetadataSlot<T> {
    /// 在后台调用。T 为只读 Arc 句柄；读取失败不缓存，下一次查询仍可重试。
    pub(super) fn get_or_load<E>(&self, load: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
        let mut slot = self.0.lock().expect("元数据读取锁未中毒");
        if let Some(existing) = slot.as_ref() {
            return Ok(existing.clone());
        }
        let value = load()?;
        *slot = Some(value.clone());
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sharing_and_invalidation_do_not_resurrect_stale_or_failed_loads() {
        let mut cache = MetadataCache::default();
        let old = cache.for_load();
        let peer = cache.for_load();
        assert!(Arc::ptr_eq(&old, &peer));
        assert_eq!(old.get_or_load(|| Err("busy")), Err("busy"));
        cache.invalidation().mark();
        let fresh = cache.for_load();
        assert!(!Arc::ptr_eq(&old, &fresh));
        let current = fresh.get_or_load(|| Ok::<_, &str>(Arc::new(17))).unwrap();
        assert_eq!(
            *old.get_or_load(|| Ok::<_, &str>(Arc::new(11))).unwrap(),
            11
        );
        let hit = cache
            .for_load()
            .get_or_load(|| Err("unexpected reload"))
            .unwrap();
        assert!(Arc::ptr_eq(&current, &hit));
        assert_eq!(*peer.get_or_load(|| Err("unexpected reload")).unwrap(), 11);
    }
}
