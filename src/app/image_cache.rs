use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use futures::{FutureExt as _, future::Shared};
use gpui_kit::{
    App, AppContext as _, Asset, AssetLogger, Entity, ImageAssetLoader, ImageCache,
    ImageCacheError, RenderImage, Resource, Task, Window,
};

/// The soft entry budget. Eviction stops short of it rather than drop an
/// image drawn moments ago, because evicting a visible cover would only
/// reload it next frame, in a loop.
const MAX_IMAGES: usize = 48;
/// The hard ceiling the visible-image grace can stretch the cache to.
const HARD_MAX_IMAGES: usize = 160;
const MAX_DECODED_BYTES: usize = 32 * 1024 * 1024;
/// An image used this recently is treated as on screen and kept.
const VISIBLE_GRACE: Duration = Duration::from_millis(500);
const FIRST_RETRY_DELAY: Duration = Duration::from_secs(5);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(5 * 60);
/// Failure counts are kept per URL across evictions. They are forgotten
/// wholesale past this many, so a long session cannot grow the map without
/// bound.
const MAX_TRACKED_FAILURES: usize = 256;

/// The retry delay after `failures` consecutive failures: 5s, doubling, up
/// to five minutes. A permanently broken URL stops costing a request every
/// few seconds.
fn retry_delay(failures: u32) -> Duration {
    FIRST_RETRY_DELAY
        .saturating_mul(1 << failures.saturating_sub(1).min(16))
        .min(MAX_RETRY_DELAY)
}

type ImageLoadingTask = Shared<Task<Result<Arc<RenderImage>, ImageCacheError>>>;

enum CacheEntry {
    Loading {
        image: ImageLoadingTask,
        retry_ready: Arc<AtomicBool>,
        notification: Option<Task<()>>,
    },
    Loaded {
        image: Arc<RenderImage>,
        decoded_bytes: usize,
    },
    Failed {
        error: ImageCacheError,
        retry_ready: Arc<AtomicBool>,
        _notification: Task<()>,
    },
}

/// What one poll of a cache entry found.
struct Poll {
    result: Option<Result<Arc<RenderImage>, ImageCacheError>>,
    /// Decoded bytes the entry just started holding (zero unless it finished
    /// loading on this poll).
    loaded_bytes: usize,
    /// The load failed on this poll.
    failed: bool,
}

impl CacheEntry {
    fn get(&mut self) -> Poll {
        match self {
            Self::Loading {
                image,
                retry_ready,
                notification,
            } => {
                let Some(result) = image.now_or_never() else {
                    return Poll {
                        result: None,
                        loaded_bytes: 0,
                        failed: false,
                    };
                };
                match result {
                    Ok(image) => {
                        let decoded_bytes = (0..image.frame_count())
                            .filter_map(|frame| image.as_bytes(frame))
                            .map(<[u8]>::len)
                            .sum();
                        *self = Self::Loaded {
                            image: image.clone(),
                            decoded_bytes,
                        };
                        Poll {
                            result: Some(Ok(image)),
                            loaded_bytes: decoded_bytes,
                            failed: false,
                        }
                    }
                    Err(error) => {
                        *self = Self::Failed {
                            error: error.clone(),
                            retry_ready: retry_ready.clone(),
                            _notification: notification
                                .take()
                                .expect("image notification task disappeared"),
                        };
                        Poll {
                            result: Some(Err(error)),
                            loaded_bytes: 0,
                            failed: true,
                        }
                    }
                }
            }
            Self::Loaded { image, .. } => Poll {
                result: Some(Ok(image.clone())),
                loaded_bytes: 0,
                failed: false,
            },
            Self::Failed { error, .. } => Poll {
                result: Some(Err(error.clone())),
                loaded_bytes: 0,
                failed: false,
            },
        }
    }

    fn retry_ready(&self) -> bool {
        matches!(self, Self::Failed { retry_ready, .. } if retry_ready.load(Ordering::Acquire))
    }
}

pub(super) struct BoundedImageCache {
    items: HashMap<Resource, CacheEntry>,
    /// Least recently used first, each with when it was last drawn.
    recency: VecDeque<(Resource, Instant)>,
    /// Consecutive load failures per resource, for the retry backoff.
    failures: HashMap<Resource, u32>,
    decoded_bytes: usize,
    hits: u64,
    misses: u64,
    retries: u64,
    evictions: u64,
}

impl BoundedImageCache {
    pub(super) fn new(cx: &mut App) -> Entity<Self> {
        let cache = cx.new(|_| Self {
            items: HashMap::new(),
            recency: VecDeque::new(),
            failures: HashMap::new(),
            decoded_bytes: 0,
            hits: 0,
            misses: 0,
            retries: 0,
            evictions: 0,
        });
        cx.observe_release(&cache, |cache, cx| {
            for item in cache.items.values_mut() {
                if let CacheEntry::Loaded { image, .. } = item {
                    cx.drop_image(image.clone(), None);
                }
            }
        })
        .detach();
        cache
    }

    fn touch(&mut self, resource: &Resource, now: Instant) {
        self.recency.retain(|(cached, _)| cached != resource);
        self.recency.push_back((resource.clone(), now));
    }

    fn evict_to_budget(
        &mut self,
        reserved_entries: usize,
        now: Instant,
        window: &mut Window,
        cx: &mut App,
    ) {
        while exceeds_cache_budget(self.items.len(), reserved_entries, self.decoded_bytes) {
            let Some((_, last_used)) = self.recency.front() else {
                break;
            };
            // Oldest first: when even the oldest was drawn moments ago, the
            // whole cache is on screen. Grow (up to the hard ceiling) rather
            // than evict covers that would reload next frame.
            if now.saturating_duration_since(*last_used) < VISIBLE_GRACE
                && self.items.len() + reserved_entries <= HARD_MAX_IMAGES
            {
                break;
            }
            let Some((resource, _)) = self.recency.pop_front() else {
                break;
            };
            if let Some(item) = self.items.remove(&resource) {
                if let CacheEntry::Loaded {
                    image,
                    decoded_bytes,
                } = item
                {
                    self.decoded_bytes = self.decoded_bytes.saturating_sub(decoded_bytes);
                    cx.drop_image(image, Some(window));
                }
                self.evictions += 1;
            }
        }
    }
}

fn exceeds_cache_budget(item_count: usize, reserved_entries: usize, decoded_bytes: usize) -> bool {
    item_count + reserved_entries > MAX_IMAGES
        || (decoded_bytes > MAX_DECODED_BYTES && item_count > 1)
}

impl ImageCache for BoundedImageCache {
    fn load(
        &mut self,
        resource: &Resource,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        let now = cx.background_executor().now();
        if self
            .items
            .get(resource)
            .is_some_and(CacheEntry::retry_ready)
        {
            self.items.remove(resource);
            self.recency.retain(|(cached, _)| cached != resource);
            self.retries += 1;
        }
        if let Some(entry) = self.items.get_mut(resource) {
            let poll = entry.get();
            self.hits += 1;
            self.touch(resource, now);
            if poll.failed {
                if self.failures.len() >= MAX_TRACKED_FAILURES {
                    self.failures.clear();
                }
                *self.failures.entry(resource.clone()).or_default() += 1;
            } else if poll.loaded_bytes > 0 {
                self.failures.remove(resource);
                self.decoded_bytes += poll.loaded_bytes;
                self.evict_to_budget(0, now, window, cx);
            }
            return poll.result;
        }

        self.misses += 1;
        self.evict_to_budget(1, now, window, cx);
        let delay = retry_delay(self.failures.get(resource).copied().unwrap_or(0) + 1);
        let future = AssetLogger::<ImageAssetLoader>::load(resource.clone(), cx);
        let image = cx.background_executor().spawn(future).shared();
        let retry_ready = Arc::new(AtomicBool::new(false));
        let entity = window.current_view();
        let notification = window.spawn(cx, {
            let image = image.clone();
            let retry_ready = retry_ready.clone();
            async move |cx| {
                let failed = image.await.is_err();
                cx.on_next_frame(move |_, cx| cx.notify(entity));
                if failed {
                    cx.background_executor().timer(delay).await;
                    retry_ready.store(true, Ordering::Release);
                    cx.on_next_frame(move |_, cx| cx.notify(entity));
                }
            }
        });
        self.items.insert(
            resource.clone(),
            CacheEntry::Loading {
                image,
                retry_ready,
                notification: Some(notification),
            },
        );
        self.touch(resource, now);
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resource(name: &'static str) -> Resource {
        Resource::Embedded(name.into())
    }

    #[test]
    fn cache_budget_combines_byte_and_entry_limits() {
        assert!(!exceeds_cache_budget(1, 0, MAX_DECODED_BYTES + 1));
        assert!(exceeds_cache_budget(2, 0, MAX_DECODED_BYTES + 1));
        assert!(exceeds_cache_budget(MAX_IMAGES, 1, 0));
    }

    #[test]
    fn touching_an_item_moves_it_to_the_lru_tail() {
        let first = resource("first");
        let second = resource("second");
        let start = Instant::now();
        let mut cache = BoundedImageCache {
            items: HashMap::new(),
            recency: VecDeque::from([(first.clone(), start), (second.clone(), start)]),
            failures: HashMap::new(),
            decoded_bytes: 0,
            hits: 0,
            misses: 0,
            retries: 0,
            evictions: 0,
        };

        let later = start + Duration::from_secs(1);
        cache.touch(&first, later);

        assert_eq!(
            cache.recency,
            VecDeque::from([(second, start), (first, later)])
        );
    }

    #[test]
    fn failed_loads_back_off_up_to_five_minutes() {
        assert_eq!(retry_delay(1), Duration::from_secs(5));
        assert_eq!(retry_delay(2), Duration::from_secs(10));
        assert_eq!(retry_delay(3), Duration::from_secs(20));
        assert_eq!(retry_delay(50), MAX_RETRY_DELAY);
    }
}
