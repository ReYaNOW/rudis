//! Lock-free single-producer single-consumer (SPSC) audio ring buffers and RT-safe wake signal.
//!
//! Designed for real-time audio callbacks (zero `unsafe`, zero heap allocation after
//! construction, cache-line padded head/tail indices, and non-blocking `try_lock` wakeups).

use std::sync::atomic::{AtomicBool, AtomicI16, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

fn lock_unpoisoned<T>(mu: &Mutex<T>) -> MutexGuard<'_, T> {
    match mu.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[repr(align(64))]
#[derive(Debug)]
struct CachePaddedUsize(AtomicUsize);

impl CachePaddedUsize {
    fn new(val: usize) -> Self {
        Self(AtomicUsize::new(val))
    }
}

/// Result of pushing a slice into an SPSC ring buffer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SpscPushResult {
    pub written: usize,
    pub dropped: usize,
}

impl SpscPushResult {
    /// Returns `true` if one or more samples could not fit and were dropped.
    #[inline]
    #[must_use]
    pub const fn overflowed(self) -> bool {
        self.dropped > 0
    }
}

fn normalized_capacity_and_mask(capacity: usize) -> (usize, usize, usize) {
    let cap = capacity.max(1);
    let buf_len = cap
        .checked_next_power_of_two()
        .unwrap_or(1_usize << (usize::BITS - 1));
    let effective_cap = cap.min(buf_len);
    (effective_cap, buf_len, buf_len - 1)
}

/// Lock-free SPSC ring buffer storing `i16` PCM samples.
#[derive(Debug)]
pub struct SpscRingI16 {
    head: CachePaddedUsize,
    tail: CachePaddedUsize,
    buf: Box<[AtomicI16]>,
    capacity: usize,
    mask: usize,
}

impl SpscRingI16 {
    /// Creates a new ring buffer with at least 1 sample of capacity (0 is clamped to 1).
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        let (effective_cap, buf_len, mask) = normalized_capacity_and_mask(capacity);
        let mut storage = Vec::with_capacity(buf_len);
        storage.resize_with(buf_len, || AtomicI16::new(0));
        Self {
            head: CachePaddedUsize::new(0),
            tail: CachePaddedUsize::new(0),
            buf: storage.into_boxed_slice(),
            capacity: effective_cap,
            mask,
        }
    }

    /// Logical capacity of the ring buffer in samples.
    #[inline]
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Approximate number of readable samples currently buffered.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        let head = self.head.0.load(Ordering::Acquire);
        let tail = self.tail.0.load(Ordering::Acquire);
        tail.wrapping_sub(head).min(self.capacity)
    }

    /// Approximate number of free sample slots available for writing.
    #[inline]
    #[must_use]
    pub fn available_write(&self) -> usize {
        self.capacity.saturating_sub(self.len())
    }

    /// Returns `true` if no samples are currently buffered.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Consumer-side reset: discards all currently buffered samples.
    pub fn clear(&self) {
        let tail = self.tail.0.load(Ordering::Acquire);
        self.head.0.store(tail, Ordering::Release);
    }

    /// Producer-side push: writes as many samples from `samples` as fit without blocking.
    ///
    /// Returns the number of samples written.
    pub fn push_slice(&self, samples: &[i16]) -> usize {
        if samples.is_empty() {
            return 0;
        }
        let tail = self.tail.0.load(Ordering::Relaxed);
        let head = self.head.0.load(Ordering::Acquire);
        let used = tail.wrapping_sub(head);
        let free = self.capacity.saturating_sub(used);
        let to_write = samples.len().min(free);
        if to_write == 0 {
            return 0;
        }
        for (i, &sample) in samples[..to_write].iter().enumerate() {
            let slot = tail.wrapping_add(i) & self.mask;
            self.buf[slot].store(sample, Ordering::Relaxed);
        }
        self.tail
            .0
            .store(tail.wrapping_add(to_write), Ordering::Release);
        to_write
    }

    /// Producer-side push returning both written and dropped sample counts.
    #[inline]
    pub fn push_slice_lossy(&self, samples: &[i16]) -> SpscPushResult {
        let written = self.push_slice(samples);
        SpscPushResult {
            written,
            dropped: samples.len().saturating_sub(written),
        }
    }

    /// Consumer-side pop: reads up to `out.len()` samples into `out`.
    pub fn pop_slice(&self, out: &mut [i16]) -> usize {
        if out.is_empty() {
            return 0;
        }
        let head = self.head.0.load(Ordering::Relaxed);
        let tail = self.tail.0.load(Ordering::Acquire);
        let avail = tail.wrapping_sub(head);
        let to_read = out.len().min(avail);
        if to_read == 0 {
            return 0;
        }
        for (i, dst) in out[..to_read].iter_mut().enumerate() {
            let slot = head.wrapping_add(i) & self.mask;
            *dst = self.buf[slot].load(Ordering::Relaxed);
        }
        self.head
            .0
            .store(head.wrapping_add(to_read), Ordering::Release);
        to_read
    }

    /// Consumer-side single-sample pop.
    pub fn pop_one(&self) -> Option<i16> {
        let head = self.head.0.load(Ordering::Relaxed);
        let tail = self.tail.0.load(Ordering::Acquire);
        if head == tail {
            return None;
        }
        let slot = head & self.mask;
        let sample = self.buf[slot].load(Ordering::Relaxed);
        self.head.0.store(head.wrapping_add(1), Ordering::Release);
        Some(sample)
    }

    /// Consumer-side discard: drops up to `n` oldest buffered samples and returns how many were dropped.
    pub fn discard(&self, n: usize) -> usize {
        if n == 0 {
            return 0;
        }
        let head = self.head.0.load(Ordering::Relaxed);
        let tail = self.tail.0.load(Ordering::Acquire);
        let avail = tail.wrapping_sub(head);
        let to_drop = n.min(avail);
        if to_drop > 0 {
            self.head
                .0
                .store(head.wrapping_add(to_drop), Ordering::Release);
        }
        to_drop
    }
}

/// Lock-free SPSC ring buffer storing `f32` PCM samples via `AtomicU32` bit representation.
#[derive(Debug)]
pub struct SpscRingF32 {
    head: CachePaddedUsize,
    tail: CachePaddedUsize,
    buf: Box<[AtomicU32]>,
    capacity: usize,
    mask: usize,
}

impl SpscRingF32 {
    /// Creates a new ring buffer with at least 1 sample of capacity (0 is clamped to 1).
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        let (effective_cap, buf_len, mask) = normalized_capacity_and_mask(capacity);
        let mut storage = Vec::with_capacity(buf_len);
        storage.resize_with(buf_len, || AtomicU32::new(0));
        Self {
            head: CachePaddedUsize::new(0),
            tail: CachePaddedUsize::new(0),
            buf: storage.into_boxed_slice(),
            capacity: effective_cap,
            mask,
        }
    }

    /// Logical capacity of the ring buffer in samples.
    #[inline]
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Approximate number of readable samples currently buffered.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        let head = self.head.0.load(Ordering::Acquire);
        let tail = self.tail.0.load(Ordering::Acquire);
        tail.wrapping_sub(head).min(self.capacity)
    }

    /// Approximate number of free sample slots available for writing.
    #[inline]
    #[must_use]
    pub fn available_write(&self) -> usize {
        self.capacity.saturating_sub(self.len())
    }

    /// Returns `true` if no samples are currently buffered.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Consumer-side reset: discards all currently buffered samples.
    pub fn clear(&self) {
        let tail = self.tail.0.load(Ordering::Acquire);
        self.head.0.store(tail, Ordering::Release);
    }

    /// Producer-side push: writes as many samples from `samples` as fit without blocking.
    ///
    /// Returns the number of samples written.
    pub fn push_slice(&self, samples: &[f32]) -> usize {
        if samples.is_empty() {
            return 0;
        }
        let tail = self.tail.0.load(Ordering::Relaxed);
        let head = self.head.0.load(Ordering::Acquire);
        let used = tail.wrapping_sub(head);
        let free = self.capacity.saturating_sub(used);
        let to_write = samples.len().min(free);
        if to_write == 0 {
            return 0;
        }
        for (i, &sample) in samples[..to_write].iter().enumerate() {
            let slot = tail.wrapping_add(i) & self.mask;
            self.buf[slot].store(sample.to_bits(), Ordering::Relaxed);
        }
        self.tail
            .0
            .store(tail.wrapping_add(to_write), Ordering::Release);
        to_write
    }

    /// Producer-side push returning both written and dropped sample counts.
    #[inline]
    pub fn push_slice_lossy(&self, samples: &[f32]) -> SpscPushResult {
        let written = self.push_slice(samples);
        SpscPushResult {
            written,
            dropped: samples.len().saturating_sub(written),
        }
    }

    /// Consumer-side pop: reads up to `out.len()` samples into `out`.
    pub fn pop_slice(&self, out: &mut [f32]) -> usize {
        if out.is_empty() {
            return 0;
        }
        let head = self.head.0.load(Ordering::Relaxed);
        let tail = self.tail.0.load(Ordering::Acquire);
        let avail = tail.wrapping_sub(head);
        let to_read = out.len().min(avail);
        if to_read == 0 {
            return 0;
        }
        for (i, dst) in out[..to_read].iter_mut().enumerate() {
            let slot = head.wrapping_add(i) & self.mask;
            *dst = f32::from_bits(self.buf[slot].load(Ordering::Relaxed));
        }
        self.head
            .0
            .store(head.wrapping_add(to_read), Ordering::Release);
        to_read
    }

    /// Consumer-side single-sample pop.
    pub fn pop_one(&self) -> Option<f32> {
        let head = self.head.0.load(Ordering::Relaxed);
        let tail = self.tail.0.load(Ordering::Acquire);
        if head == tail {
            return None;
        }
        let slot = head & self.mask;
        let sample = f32::from_bits(self.buf[slot].load(Ordering::Relaxed));
        self.head.0.store(head.wrapping_add(1), Ordering::Release);
        Some(sample)
    }

    /// Consumer-side discard: drops up to `n` oldest buffered samples and returns how many were dropped.
    pub fn discard(&self, n: usize) -> usize {
        if n == 0 {
            return 0;
        }
        let head = self.head.0.load(Ordering::Relaxed);
        let tail = self.tail.0.load(Ordering::Acquire);
        let avail = tail.wrapping_sub(head);
        let to_drop = n.min(avail);
        if to_drop > 0 {
            self.head
                .0
                .store(head.wrapping_add(to_drop), Ordering::Release);
        }
        to_drop
    }
}

/// Real-time safe wake signal for pairing an audio callback with a worker thread.
///
/// [`notify_rt`](Self::notify_rt) never blocks: it sets an atomic pending flag and only
/// signals the condvar when `try_lock` succeeds. [`notify_blocking`](Self::notify_blocking)
/// acquires the lock to guarantee immediate wakeup on teardown or device switches.
#[derive(Debug)]
pub struct AudioWakeSignal {
    pending: AtomicBool,
    /// Primary single-waiter slot for the SPSC consumer thread.
    ///
    /// Waiters register their `Thread` handle and release this lock *before* checking `pending`
    /// and calling `thread::park_timeout`, so `notify_rt()` never loses a wakeup:
    /// - if `try_lock` fails, the primary waiter is registering (and will observe `pending == true`
    ///   immediately after unlocking) or already awake and deregistering;
    /// - if `try_lock` succeeds, `Thread::unpark()` stores a permit that survives even if it
    ///   races ahead of `thread::park_timeout`.
    waiter: Mutex<Option<Thread>>,
    /// Fallback condvar only used if a second thread calls `wait_timeout` concurrently while
    /// another waiter already owns `waiter`.
    extra_waiters: AtomicUsize,
    extra_mu: Mutex<()>,
    extra_cv: Condvar,
}

impl Default for AudioWakeSignal {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioWakeSignal {
    /// Creates a new idle wake signal.
    #[must_use]
    pub fn new() -> Self {
        Self {
            pending: AtomicBool::new(false),
            waiter: Mutex::new(None),
            extra_waiters: AtomicUsize::new(0),
            extra_mu: Mutex::new(()),
            extra_cv: Condvar::new(),
        }
    }

    /// Non-blocking wakeup intended for real-time audio callbacks.
    pub fn notify_rt(&self) {
        self.pending.store(true, Ordering::SeqCst);
        if let Ok(guard) = self.waiter.try_lock()
            && let Some(thread) = guard.as_ref()
        {
            thread.unpark();
        }
        if self.extra_waiters.load(Ordering::SeqCst) > 0
            && let Ok(_guard) = self.extra_mu.try_lock()
        {
            self.extra_cv.notify_all();
        }
    }

    /// Blocking wakeup intended for non-RT teardown, stop flags, or device switches.
    pub fn notify_blocking(&self) {
        self.pending.store(true, Ordering::SeqCst);
        let guard = lock_unpoisoned(&self.waiter);
        if let Some(thread) = guard.as_ref() {
            thread.unpark();
        }
        drop(guard);
        if self.extra_waiters.load(Ordering::SeqCst) > 0 {
            let _guard = lock_unpoisoned(&self.extra_mu);
            self.extra_cv.notify_all();
        }
    }

    /// Waits up to `timeout` for a pending notification.
    ///
    /// Returns `true` if a notification was consumed, or `false` if the timeout elapsed.
    pub fn wait_timeout(&self, timeout: Duration) -> bool {
        if self.pending.swap(false, Ordering::SeqCst) {
            return true;
        }
        if timeout.is_zero() {
            return false;
        }

        let claimed_primary = {
            let mut slot = lock_unpoisoned(&self.waiter);
            if slot.is_none() {
                *slot = Some(thread::current());
                true
            } else {
                false
            }
        };

        let deadline = Instant::now() + timeout;
        if claimed_primary {
            let mut woken = false;
            loop {
                if self.pending.swap(false, Ordering::SeqCst) {
                    woken = true;
                    break;
                }
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                if remaining.is_zero() {
                    break;
                }
                thread::park_timeout(remaining);
            }
            let mut slot = lock_unpoisoned(&self.waiter);
            *slot = None;
            return woken;
        }

        let mut guard = lock_unpoisoned(&self.extra_mu);
        self.extra_waiters.fetch_add(1, Ordering::SeqCst);
        let mut woken = false;
        loop {
            if self.pending.swap(false, Ordering::SeqCst) {
                woken = true;
                break;
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            if remaining.is_zero() {
                break;
            }
            let (next_guard, wait_res) = match self.extra_cv.wait_timeout(guard, remaining) {
                Ok(pair) => pair,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard = next_guard;
            if self.pending.swap(false, Ordering::SeqCst) {
                woken = true;
                break;
            }
            if wait_res.timed_out() {
                break;
            }
        }
        self.extra_waiters.fetch_sub(1, Ordering::SeqCst);
        woken
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn spsc_i16_wraparound_fifo_and_overflow_accounting() {
        let ring = SpscRingI16::with_capacity(6);
        assert_eq!(ring.capacity(), 6);
        assert!(ring.is_empty());
        assert_eq!(ring.available_write(), 6);

        let r1 = ring.push_slice_lossy(&[1, 2, 3, 4]);
        assert_eq!(
            r1,
            SpscPushResult {
                written: 4,
                dropped: 0
            }
        );
        assert!(!r1.overflowed());
        assert_eq!(ring.len(), 4);
        assert_eq!(ring.available_write(), 2);

        // Overflow: only 2 slots free, 3 dropped.
        let r2 = ring.push_slice_lossy(&[5, 6, 7, 8, 9]);
        assert_eq!(
            r2,
            SpscPushResult {
                written: 2,
                dropped: 3
            }
        );
        assert!(r2.overflowed());
        assert_eq!(ring.len(), 6);
        assert_eq!(ring.available_write(), 0);

        // Pop 3 to advance head past halfway, then push 3 to wrap around backing buffer.
        let mut out = [0_i16; 3];
        assert_eq!(ring.pop_slice(&mut out), 3);
        assert_eq!(out, [1, 2, 3]);
        assert_eq!(ring.push_slice(&[10, 11, 12]), 3);

        // Discard 1, pop_one 1, then drain remaining.
        assert_eq!(ring.discard(1), 1); // drops 4
        assert_eq!(ring.pop_one(), Some(5));
        let mut rest = [0_i16; 8];
        assert_eq!(ring.pop_slice(&mut rest), 4);
        assert_eq!(&rest[..4], &[6, 10, 11, 12]);
        assert!(ring.is_empty());
        assert_eq!(ring.pop_one(), None);
    }

    #[test]
    fn spsc_f32_wraparound_and_edge_cases() {
        // Capacity 0 clamps to 1 without panicking.
        let tiny = SpscRingF32::with_capacity(0);
        assert_eq!(tiny.capacity(), 1);
        assert_eq!(tiny.push_slice(&[]), 0);
        let res = tiny.push_slice_lossy(&[0.25, 0.5, 0.75]);
        assert_eq!(
            res,
            SpscPushResult {
                written: 1,
                dropped: 2
            }
        );
        assert_eq!(tiny.pop_one(), Some(0.25));
        assert!(tiny.is_empty());

        // Non-power-of-two capacity with repeated wraparound.
        let ring = SpscRingF32::with_capacity(5);
        for round in 0..20 {
            let base = round as f32 * 10.0;
            assert_eq!(ring.push_slice(&[base + 1.0, base + 2.0, base + 3.0]), 3);
            let mut out = [0.0_f32; 3];
            assert_eq!(ring.pop_slice(&mut out), 3);
            assert_eq!(out, [base + 1.0, base + 2.0, base + 3.0]);
        }
        assert_eq!(ring.push_slice(&[1.0, 2.0]), 2);
        ring.clear();
        assert!(ring.is_empty());
        assert_eq!(ring.discard(10), 0);
        assert_eq!(ring.pop_slice(&mut []), 0);
    }

    #[test]
    fn spsc_i16_two_thread_500k_concurrent_stress() {
        const TOTAL: usize = 500_000;
        let ring = Arc::new(SpscRingI16::with_capacity(1024));
        let prod_ring = Arc::clone(&ring);

        let producer = thread::spawn(move || {
            let mut sent = 0_usize;
            let mut batch = [0_i16; 73];
            while sent < TOTAL {
                let n = (TOTAL - sent).min(batch.len());
                for (i, slot) in batch[..n].iter_mut().enumerate() {
                    *slot = ((sent + i) % 32_000) as i16;
                }
                let mut offset = 0;
                while offset < n {
                    let w = prod_ring.push_slice(&batch[offset..n]);
                    if w == 0 {
                        thread::yield_now();
                    } else {
                        offset += w;
                    }
                }
                sent += n;
            }
        });

        let mut received = 0_usize;
        let mut buf = [0_i16; 61];
        while received < TOTAL {
            let n = ring.pop_slice(&mut buf);
            if n == 0 {
                thread::yield_now();
                continue;
            }
            for &sample in &buf[..n] {
                let expected = (received % 32_000) as i16;
                assert_eq!(sample, expected, "mismatch at sample index {received}");
                received += 1;
            }
        }

        producer.join().expect("producer thread panicked");
        assert!(ring.is_empty());
    }

    #[test]
    fn spsc_f32_two_thread_500k_concurrent_stress() {
        const TOTAL: usize = 500_000;
        let ring = Arc::new(SpscRingF32::with_capacity(1024));
        let prod_ring = Arc::clone(&ring);

        let producer = thread::spawn(move || {
            let mut sent = 0_usize;
            let mut batch = [0.0_f32; 64];
            while sent < TOTAL {
                let n = (TOTAL - sent).min(batch.len());
                for (i, slot) in batch[..n].iter_mut().enumerate() {
                    *slot = ((sent + i) & 0xFFFF) as f32 * 0.0001;
                }
                let mut offset = 0;
                while offset < n {
                    let w = prod_ring.push_slice(&batch[offset..n]);
                    if w == 0 {
                        thread::yield_now();
                    } else {
                        offset += w;
                    }
                }
                sent += n;
            }
        });

        let mut received = 0_usize;
        let mut buf = [0.0_f32; 59];
        while received < TOTAL {
            let n = ring.pop_slice(&mut buf);
            if n == 0 {
                thread::yield_now();
                continue;
            }
            for &sample in &buf[..n] {
                let expected = ((received) & 0xFFFF) as f32 * 0.0001;
                assert_eq!(
                    sample.to_bits(),
                    expected.to_bits(),
                    "bit mismatch at sample index {received}"
                );
                received += 1;
            }
        }

        producer.join().expect("producer thread panicked");
        assert!(ring.is_empty());
    }

    #[test]
    fn audio_wake_signal_immediate_wake_and_stop_flag_exit() {
        let wake = Arc::new(AudioWakeSignal::new());

        // Pre-notified wake returns immediately.
        wake.notify_rt();
        let start = Instant::now();
        assert!(wake.wait_timeout(Duration::from_secs(2)));
        assert!(start.elapsed() < Duration::from_millis(100));

        // Blocking wait wakes promptly on notify_blocking + stop_flag.
        let stop = Arc::new(AtomicBool::new(false));
        let wake_w = Arc::clone(&wake);
        let stop_w = Arc::clone(&stop);
        let worker = thread::spawn(move || {
            let t0 = Instant::now();
            while !stop_w.load(Ordering::Acquire) {
                let _ = wake_w.wait_timeout(Duration::from_secs(5));
            }
            t0.elapsed()
        });

        thread::sleep(Duration::from_millis(15));
        stop.store(true, Ordering::Release);
        wake.notify_blocking();

        let elapsed = worker.join().expect("worker thread panicked");
        assert!(
            elapsed < Duration::from_millis(500),
            "expected prompt exit, took {elapsed:?}"
        );
    }

    #[test]
    fn audio_wake_signal_notify_rt_never_loses_wakeup_under_contention() {
        let wake = Arc::new(AudioWakeSignal::new());
        let round = Arc::new(AtomicUsize::new(0));
        let iterations = 2000_usize;

        let wake_p = Arc::clone(&wake);
        let round_p = Arc::clone(&round);
        let producer = thread::spawn(move || {
            for r in 1..=iterations {
                while round_p.load(Ordering::Acquire) < r {
                    std::hint::spin_loop();
                }
                // Vary timing slightly to hammer the register/check/park boundary.
                for _ in 0..(r & 0x1F) {
                    std::hint::spin_loop();
                }
                wake_p.notify_rt();
            }
        });

        let started = Instant::now();
        for r in 1..=iterations {
            round.store(r, Ordering::Release);
            let woken = wake.wait_timeout(Duration::from_millis(100));
            assert!(woken, "lost RT wakeup at iteration {r}");
        }
        let total_elapsed = started.elapsed();
        producer.join().expect("producer thread panicked");
        assert!(
            total_elapsed < Duration::from_secs(2),
            "RT wakeup stress test took too long ({total_elapsed:?}), possible lost wakeups"
        );
    }
}
