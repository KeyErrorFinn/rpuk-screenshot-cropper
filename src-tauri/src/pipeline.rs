//! Limits on simultaneous image work, and the thumbnail cache.

use crate::error::Result;
use crate::node_compat::{js_number, Stats};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime};

pub const IMAGE_LOAD_CONCURRENCY: usize = 6;

/// Runs `mapper` on every item with at most `limit` at once, and returns the results in order.
pub fn map_concurrent<T: Sync, R: Send>(
    items: &[T],
    limit: usize,
    mapper: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    let results = try_map_concurrent(items, limit, |item| Ok::<R, ()>(mapper(item)));
    results.unwrap_or_default()
}

/// Like `map_concurrent`, but starts nothing more after the first failure.
pub fn try_map_concurrent<T: Sync, R: Send, E: Send>(
    items: &[T],
    limit: usize,
    mapper: impl Fn(&T) -> std::result::Result<R, E> + Sync,
) -> std::result::Result<Vec<R>, E> {
    let next = AtomicUsize::new(0);
    let stopped = AtomicBool::new(false);
    let failure = Mutex::new(None);
    let mut results: Vec<(usize, R)> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..limit.max(1).min(items.len()))
            .map(|_| {
                scope.spawn(|| {
                    let mut finished = Vec::new();
                    while !stopped.load(Ordering::SeqCst) {
                        let index = next.fetch_add(1, Ordering::SeqCst);
                        let Some(item) = items.get(index) else { break };
                        match mapper(item) {
                            Ok(result) => finished.push((index, result)),
                            Err(error) => {
                                stopped.store(true, Ordering::SeqCst);
                                failure.lock().unwrap().get_or_insert(error);
                            }
                        }
                    }
                    finished
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| {
                worker
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
            .collect()
    });
    if let Some(error) = failure.into_inner().unwrap() {
        return Err(error);
    }
    results.sort_by_key(|(index, _)| *index);
    Ok(results.into_iter().map(|(_, result)| result).collect())
}

/// Lets a fixed number of threads through at once.
pub struct Limiter {
    free: Mutex<usize>,
    changed: Condvar,
}

impl Limiter {
    pub fn new(limit: usize) -> Self {
        Self {
            free: Mutex::new(limit),
            changed: Condvar::new(),
        }
    }

    pub fn run<T>(&self, task: impl FnOnce() -> T) -> T {
        struct Permit<'a>(&'a Limiter);
        impl Drop for Permit<'_> {
            fn drop(&mut self) {
                *self.0.free.lock().unwrap() += 1;
                self.0.changed.notify_one();
            }
        }
        let mut free = self.free.lock().unwrap();
        while *free == 0 {
            free = self.changed.wait(free).unwrap();
        }
        *free -= 1;
        drop(free);
        let _permit = Permit(self);
        task()
    }
}

pub fn sha256_hex(value: &str) -> String {
    format!("{:x}", Sha256::digest(value.as_bytes()))
}

/// Also the older fingerprint that early favourites and uploads were saved under.
pub fn cache_key(path: &str, size: u64, mtime_ms: f64) -> String {
    sha256_hex(&format!(
        "{path}\0{}\0{}",
        js_number(size as f64),
        js_number(mtime_ms)
    ))
}

type Job = Arc<Mutex<()>>;

pub struct ThumbnailCache {
    directory: PathBuf,
    jobs: Mutex<HashMap<String, Job>>,
}

impl ThumbnailCache {
    pub fn new(directory: PathBuf) -> Self {
        Self {
            directory,
            jobs: Mutex::default(),
        }
    }

    /// The cached thumbnail, or a new one. Requests for the same image wait for the first instead of repeating it.
    pub fn get(
        &self,
        path: &str,
        stats: &Stats,
        create: impl FnOnce() -> Result<Vec<u8>>,
    ) -> Result<Vec<u8>> {
        let key = cache_key(path, stats.size, stats.mtime_ms);
        let job = self
            .jobs
            .lock()
            .unwrap()
            .entry(key.clone())
            .or_default()
            .clone();
        let result = {
            let _running = job.lock().unwrap_or_else(|error| error.into_inner());
            self.read_or_create(&key, create)
        };
        let mut jobs = self.jobs.lock().unwrap();
        // Two owners left means only the map and this call: nobody else is waiting.
        if Arc::strong_count(&job) <= 2 {
            jobs.remove(&key);
        }
        result
    }

    fn read_or_create(
        &self,
        key: &str,
        create: impl FnOnce() -> Result<Vec<u8>>,
    ) -> Result<Vec<u8>> {
        fs::create_dir_all(&self.directory)?;
        let cached = self.directory.join(format!("{key}.webp"));
        match fs::read(&cached) {
            Ok(thumbnail) if !thumbnail.is_empty() => {
                // The clean-up keeps the thumbnails that were used last.
                if let Ok(file) = fs::OpenOptions::new().write(true).open(&cached) {
                    let _ = file.set_modified(SystemTime::now());
                }
                return Ok(thumbnail);
            }
            Err(error) if error.kind() != ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
        let thumbnail = create()?;
        fs::write(&cached, &thumbnail)?;
        Ok(thumbnail)
    }

    /// Removes thumbnails unused for 30 days, and all but the newest 2000.
    pub fn clean(&self) -> Result<()> {
        clean_directory(
            &self.directory,
            Duration::from_secs(30 * 24 * 60 * 60),
            2000,
        )
    }
}

fn clean_directory(directory: &Path, maximum_age: Duration, maximum_files: usize) -> Result<()> {
    fs::create_dir_all(directory)?;
    let mut files: Vec<(SystemTime, PathBuf)> = fs::read_dir(directory)?
        .flatten()
        .filter_map(|entry| {
            let metadata = entry.metadata().ok()?;
            metadata
                .is_file()
                .then(|| Some((metadata.modified().ok()?, entry.path())))?
        })
        .collect();
    files.sort_by_key(|file| std::cmp::Reverse(file.0));
    let cutoff = SystemTime::now() - maximum_age;
    for (index, (modified, path)) in files.iter().enumerate() {
        if index >= maximum_files || *modified < cutoff {
            let _ = fs::remove_file(path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stats(size: u64, mtime_ms: f64) -> Stats {
        Stats {
            dev: 1,
            ino: 1,
            size,
            mtime_ms,
            birthtime_ms: 0.0,
            is_directory: false,
        }
    }

    #[test]
    fn concurrent_mapping_keeps_order_and_its_limit() {
        let active = AtomicUsize::new(0);
        let most = AtomicUsize::new(0);
        let items: Vec<u64> = (0..12).rev().collect();
        let result = map_concurrent(&items, 3, |item| {
            most.fetch_max(active.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(*item));
            active.fetch_sub(1, Ordering::SeqCst);
            item * 2
        });
        assert_eq!(
            result,
            items.iter().map(|item| item * 2).collect::<Vec<_>>()
        );
        assert_eq!(most.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn a_failure_stops_further_work() {
        let started = AtomicUsize::new(0);
        let result = try_map_concurrent(&[1, 2, 3, 4], 1, |item| {
            started.fetch_add(1, Ordering::SeqCst);
            if *item == 2 {
                Err("two")
            } else {
                Ok(*item)
            }
        });
        assert_eq!(result, Err("two"));
        assert_eq!(started.load(Ordering::SeqCst), 2);
    }

    /// Expected value from getThumbnailCacheKey in the Electron version.
    #[test]
    fn cache_keys_match_the_electron_version() {
        assert_eq!(
            cache_key("C:/screenshots/a.png", 100, 10.0),
            sha256_hex("C:/screenshots/a.png\u{0}100\u{0}10")
        );
        let original = cache_key("a.png", 100, 1798069773598.4446);
        assert_eq!(original, sha256_hex("a.png\u{0}100\u{0}1798069773598.4446"));
        assert_ne!(original, cache_key("a.png", 101, 1798069773598.4446));
        assert_ne!(original, cache_key("a.png", 100, 1798069773599.0));
    }

    #[test]
    fn a_cached_thumbnail_is_not_made_again() {
        let directory = tempfile::tempdir().unwrap();
        let cache = ThumbnailCache::new(directory.path().join("cache"));
        let made = cache.get("a.png", &stats(10, 20.0), || Ok(b"generated".to_vec()));
        assert_eq!(made.unwrap(), b"generated");
        let again = cache.get("a.png", &stats(10, 20.0), || {
            panic!("must come from the cache")
        });
        assert_eq!(again.unwrap(), b"generated");
        assert!(cache.jobs.lock().unwrap().is_empty());
    }

    #[test]
    fn simultaneous_requests_make_one_thumbnail() {
        let directory = tempfile::tempdir().unwrap();
        let cache = ThumbnailCache::new(directory.path().into());
        let made = AtomicUsize::new(0);
        map_concurrent(&[(); 8], 8, |()| {
            cache
                .get("a.png", &stats(1, 1.0), || {
                    made.fetch_add(1, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(20));
                    Ok(vec![1])
                })
                .unwrap()
        });
        assert_eq!(made.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn cleaning_removes_old_and_surplus_thumbnails() {
        let directory = tempfile::tempdir().unwrap();
        for (index, days) in [0, 1, 2, 40].into_iter().enumerate() {
            let path = directory.path().join(format!("{index}.webp"));
            fs::write(&path, "x").unwrap();
            let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
            file.set_modified(SystemTime::now() - Duration::from_secs(days * 86400))
                .unwrap();
        }
        clean_directory(directory.path(), Duration::from_secs(30 * 86400), 2).unwrap();
        let mut left: Vec<_> = fs::read_dir(directory.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name())
            .collect();
        left.sort();
        assert_eq!(left, ["0.webp", "1.webp"]);
    }
}
