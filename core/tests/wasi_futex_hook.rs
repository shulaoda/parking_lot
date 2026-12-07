//! On threaded WASI, wasi-libc sends every futex wait through
//! `__wasilibc_futex_wait_maybe_busy`. A host overrides it to busy-wait on a
//! thread that must not block: emnapi does this on a browser's main thread,
//! where `memory.atomic.wait` traps. This test overrides the hook the same way
//! and checks that a marked thread waits through it in every primitive.
//!
//! Run with wasmtime 35 or older (later versions dropped wasi-threads):
//! CARGO_TARGET_WASM32_WASIP1_THREADS_RUNNER="wasmtime run -W threads=y -S threads=y" \
//!   cargo test -p parking_lot_core --target wasm32-wasip1-threads --test wasi_futex_hook
#![cfg(parking_lot_core_wasi_threads)]

use parking_lot::{Condvar, Mutex, Once, RwLock};
use std::cell::Cell;
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const ETIMEDOUT: i32 = 73;

thread_local! {
    static MARKED: Cell<bool> = const { Cell::new(false) };
}
static MARKED_WAITS: AtomicUsize = AtomicUsize::new(0);

extern "C" {
    fn __wasilibc_futex_wait_atomic_wait(addr: *mut i32, val: i32, max_wait_ns: i64) -> i32;
}

#[no_mangle]
unsafe extern "C" fn __wasilibc_futex_wait_maybe_busy(
    addr: *mut i32,
    val: i32,
    max_wait_ns: i64,
) -> i32 {
    if !MARKED.with(Cell::get) {
        return unsafe { __wasilibc_futex_wait_atomic_wait(addr, val, max_wait_ns) };
    }
    MARKED_WAITS.fetch_add(1, Ordering::SeqCst);
    let end = u64::try_from(max_wait_ns)
        .ok()
        .map(|ns| Instant::now() + Duration::from_nanos(ns));
    let value = unsafe { AtomicI32::from_ptr(addr) };
    while value.load(Ordering::SeqCst) == val {
        if end.is_some_and(|end| Instant::now() >= end) {
            return -ETIMEDOUT;
        }
        std::hint::spin_loop();
    }
    0
}

const HOLD: Duration = Duration::from_millis(100);

/// Runs `hold` on a new thread, waits until it has taken its lock, then runs
/// `wait` on a marked thread and returns how many waits went through the hook.
fn marked_waits(hold: impl FnOnce(&dyn Fn()) + Send + 'static, wait: impl FnOnce() + Send + 'static) -> usize {
    let held = Arc::new((Mutex::new(false), Condvar::new()));
    let held2 = held.clone();
    let holder = thread::spawn(move || {
        hold(&|| {
            *held2.0.lock() = true;
            held2.1.notify_one();
        })
    });
    {
        let mut ready = held.0.lock();
        while !*ready {
            held.1.wait(&mut ready);
        }
    }
    let waiter = thread::spawn(move || {
        MARKED.with(|m| m.set(true));
        let before = MARKED_WAITS.load(Ordering::SeqCst);
        wait();
        MARKED_WAITS.load(Ordering::SeqCst) - before
    });
    let waits = waiter.join().unwrap();
    holder.join().unwrap();
    waits
}

#[test]
fn every_wait_goes_through_the_futex_hook() {
    let mutex = Arc::new(Mutex::new(0));
    let m = mutex.clone();
    let mutex_waits = marked_waits(
        move |held| {
            let _guard = m.lock();
            held();
            thread::sleep(HOLD);
        },
        move || *mutex.lock() += 1,
    );

    let rwlock = Arc::new(RwLock::new(0));
    let r = rwlock.clone();
    let rwlock_waits = marked_waits(
        move |held| {
            let _guard = r.write();
            held();
            thread::sleep(HOLD);
        },
        move || assert_eq!(*rwlock.read(), 0),
    );

    let pair = Arc::new((Mutex::new(false), Condvar::new()));
    let p = pair.clone();
    let condvar_waits = marked_waits(
        move |held| {
            held();
            thread::sleep(HOLD);
            *p.0.lock() = true;
            p.1.notify_one();
        },
        move || {
            let mut done = pair.0.lock();
            while !*done {
                pair.1.wait(&mut done);
            }
        },
    );

    let once = Arc::new(Once::new());
    let o = once.clone();
    let once_waits = marked_waits(
        move |held| {
            o.call_once(|| {
                held();
                thread::sleep(HOLD);
            })
        },
        move || once.call_once(|| unreachable!()),
    );

    let waits = [mutex_waits, rwlock_waits, condvar_waits, once_waits];
    println!("marked-thread waits through the hook (Mutex, RwLock, Condvar, Once): {waits:?}");
    assert!(waits.iter().all(|&n| n > 0), "a wait bypassed the futex hook: {waits:?}");
}
