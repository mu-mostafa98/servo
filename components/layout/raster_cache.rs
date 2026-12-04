/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Bounded cache of CPU-rasterized SVG shape pixels.
//!
//! The SVG engine rasterizes complex shapes (`path`/`polygon`/`polyline`) with
//! `vello_cpu` during display-list construction. That work is expensive and
//! used to repeat on every display-list build — every hover, `:active` or
//! class change re-drew every shape.
//!
//! This cache stores the produced pixels keyed by the engine's **content
//! fingerprint** (see `servo_svg`'s `raster_content_key`): geometry, resolved
//! paint and style. The fingerprint deliberately excludes translation, so
//! moving a shape without changing its content also reuses the pixels.
//!
//! Entries are bounded by a byte budget and evicted least-recently-used. The
//! pixel allocations are shared (`Arc`) with the image cache's upload, so an
//! entry costs memory only once.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use servo_svg::{CachedRaster, RasterCache};

/// Byte budget for cached raster pixels. Matches the image cache's raw-pixel
/// budget, so both together stay within a predictable bound.
const RASTER_CACHE_BYTES_LIMIT: usize = 64 * 1024 * 1024;

#[derive(Default)]
struct CacheState {
    entries: HashMap<u64, Arc<CachedRaster>>,
    /// Insertion order for LRU eviction (front = least recently used).
    order: VecDeque<u64>,
    /// Sum of `data.len()` for every entry.
    bytes: usize,
}

/// The layout-thread raster cache, shared across reflows through the
/// [`crate::context::LayoutContext`] (like the SVG subtree cache).
pub(crate) struct RasterCacheImpl {
    state: Mutex<CacheState>,
    /// Byte budget; injectable so tests can exercise eviction cheaply.
    bytes_limit: usize,
}

impl Default for RasterCacheImpl {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            bytes_limit: RASTER_CACHE_BYTES_LIMIT,
        }
    }
}

impl RasterCacheImpl {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    fn with_limit(bytes_limit: usize) -> Self {
        Self {
            state: Mutex::default(),
            bytes_limit,
        }
    }
}

impl RasterCache for RasterCacheImpl {
    fn get(&self, key: u64) -> Option<Arc<CachedRaster>> {
        let mut state = self.state.lock().ok()?;
        let raster = state.entries.get(&key).cloned()?;
        // Touch for LRU.
        if let Some(position) = state.order.iter().position(|entry| *entry == key) {
            state.order.remove(position);
        }
        state.order.push_back(key);
        Some(raster)
    }

    fn put(&self, key: u64, raster: Arc<CachedRaster>) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if let Some(previous) = state.entries.remove(&key) {
            state.bytes = state.bytes.saturating_sub(previous.data.len());
            if let Some(position) = state.order.iter().position(|entry| *entry == key) {
                state.order.remove(position);
            }
        }
        state.bytes += raster.data.len();
        state.entries.insert(key, raster);
        state.order.push_back(key);

        while state.bytes > self.bytes_limit && state.order.len() > 1 {
            let Some(oldest) = state.order.pop_front() else {
                break;
            };
            if let Some(entry) = state.entries.remove(&oldest) {
                state.bytes = state.bytes.saturating_sub(entry.data.len());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raster(bytes: usize) -> Arc<CachedRaster> {
        Arc::new(CachedRaster {
            width: 1,
            height: 1,
            scale: 1.0,
            content_hash: 1,
            data: Arc::new(vec![0u8; bytes]),
        })
    }

    #[test]
    fn get_returns_stored_raster() {
        let cache = RasterCacheImpl::with_limit(1000);
        assert!(cache.get(7).is_none());
        cache.put(7, raster(4));
        let hit = cache.get(7).expect("entry present");
        assert_eq!(hit.data.len(), 4);
    }

    #[test]
    fn put_replaces_and_accounts_bytes() {
        let cache = RasterCacheImpl::with_limit(1000);
        cache.put(1, raster(10));
        cache.put(1, raster(6));
        let state = cache.state.lock().unwrap();
        assert_eq!(state.entries.len(), 1);
        assert_eq!(state.bytes, 6);
    }

    #[test]
    fn evicts_least_recently_used_over_budget() {
        let cache = RasterCacheImpl::with_limit(10);
        cache.put(1, raster(6));
        cache.put(2, raster(6));
        assert!(cache.get(1).is_none(), "oldest entry evicted");
        assert!(cache.get(2).is_some(), "newest entry kept");
    }

    #[test]
    fn get_touches_lru_order() {
        let cache = RasterCacheImpl::with_limit(10);
        cache.put(1, raster(4));
        cache.put(2, raster(4));
        // Touch 1 so 2 becomes the oldest entry.
        assert!(cache.get(1).is_some());
        cache.put(3, raster(4));
        assert!(cache.get(1).is_some(), "recently used entry survives");
        assert!(cache.get(2).is_none(), "untouched entry evicted");
        assert!(cache.get(3).is_some());
    }
}
