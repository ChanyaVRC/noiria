//! コーデック用の常駐ワーカースレッドプール（`std` のみ）。
//!
//! デコードのたびに `std::thread::scope` でスレッドを起動すると、小〜中サイズの画像では
//! 起動コストが展開時間に並ぶ。初回利用時にワーカーを起動して常駐させ、以後は仕事を
//! チャネルで渡すだけにする。呼び出し元も仕事を取りに行くので、ワーカーが別の仕事で
//! 埋まっていても `for_each` は呼び出し元だけで完了でき、デッドロックしない。

use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};

/// 呼び出し元を含めた最大並列度。pak の画像は 4 ストリップなので、それを超える分は使わない。
const MAX_PARALLELISM: usize = 8;

/// `call(data, i)` で `f(i)` を呼ぶ、型を消した仕事。
struct Job {
    call: unsafe fn(*const (), usize),
    data: *const (),
    n: usize,
    next: AtomicUsize,
    done: Mutex<usize>,
    all_done: Condvar,
    panicked: AtomicBool,
}

// SAFETY: `data` は `F: Sync` を指し、`call` を通してしか参照しない。`for_each` は
// 取り出された全添字の `call` が終わるまで戻らない（パニック時も `WaitAll` の drop で待つ）ので、
// 参照される間は常に有効。添字を取り損ねたワーカーは `data` に触れない。
unsafe impl Send for Job {}
// SAFETY: 同上。`call` は `F: Sync` の共有参照経由でしか `f` を呼ばない。
unsafe impl Sync for Job {}

/// # Safety
/// `data` は生存中の `F` を指していること。
unsafe fn call_erased<F: Fn(usize) + Sync>(data: *const (), i: usize) {
    // SAFETY: 呼び出し側の契約（`data` は生存中の `F`）。
    let f = unsafe { &*data.cast::<F>() };
    f(i);
}

fn lock(m: &Mutex<usize>) -> MutexGuard<'_, usize> {
    // 中で panic しないので毒化は起きないが、起きても計数自体は正しい。
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Job {
    /// 添字が尽きるまで取り出して実行する。
    fn work(&self) {
        loop {
            let i = self.next.fetch_add(1, Ordering::Relaxed);
            if i >= self.n {
                return;
            }
            // SAFETY: `i < n` を取り出した参加者がいる間、`for_each` は戻らない（`Job` の SAFETY 参照）。
            let r = catch_unwind(AssertUnwindSafe(|| unsafe { (self.call)(self.data, i) }));
            if r.is_err() {
                self.panicked.store(true, Ordering::Relaxed);
            }
            let mut done = lock(&self.done);
            *done += 1;
            if *done == self.n {
                self.all_done.notify_all();
            }
        }
    }
}

/// drop 時に全添字の完了を待つ。呼び出し元の `f` がパニックしても、ワーカーが `f` を
/// 使い終わる前にスタックを巻き戻さないため。
struct WaitAll<'a>(&'a Job);

impl Drop for WaitAll<'_> {
    fn drop(&mut self) {
        let job = self.0;
        // 呼び出し元が先に巻き戻る場合でも、未着手の添字を自分で消化してから待つ。
        job.work();
        let mut done = lock(&job.done);
        while *done < job.n {
            done = job.all_done.wait(done).unwrap_or_else(|e| e.into_inner());
        }
    }
}

struct Pool {
    workers: Vec<Mutex<Sender<Arc<Job>>>>,
    rotate: AtomicUsize,
}

fn pool() -> &'static Pool {
    static POOL: OnceLock<Pool> = OnceLock::new();
    POOL.get_or_init(|| {
        let n = std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(MAX_PARALLELISM)
            - 1;
        let mut workers = Vec::with_capacity(n);
        for k in 0..n {
            let (tx, rx) = channel::<Arc<Job>>();
            let spawned = std::thread::Builder::new()
                .name(format!("noiria-codec-{k}"))
                .spawn(move || {
                    for job in rx {
                        job.work();
                    }
                });
            // 起動できなかった分は呼び出し元が肩代わりするだけなので、エラーにしない。
            if spawned.is_ok() {
                workers.push(Mutex::new(tx));
            }
        }
        Pool {
            workers,
            rotate: AtomicUsize::new(0),
        }
    })
}

/// `f(0)`〜`f(n - 1)` を常駐ワーカーと呼び出し元で分担して実行し、全部終わってから戻る。
/// 実行順と担当スレッドは不定。`f` がパニックした場合は全添字の終了を待ってから再送出する。
pub(crate) fn for_each<F: Fn(usize) + Sync>(n: usize, f: F) {
    let pool = pool();
    let helpers = n.saturating_sub(1).min(pool.workers.len());
    if helpers == 0 {
        (0..n).for_each(f);
        return;
    }
    let job = Arc::new(Job {
        call: call_erased::<F>,
        data: (&raw const f).cast(),
        n,
        next: AtomicUsize::new(0),
        done: Mutex::new(0),
        all_done: Condvar::new(),
        panicked: AtomicBool::new(false),
    });
    // 1 件でも送信した後に途中パニックしても、稼働中ワーカーの完了を待ってから `f` を解放する。
    let wait = WaitAll(&job);
    let first = pool.rotate.fetch_add(helpers, Ordering::Relaxed);
    for k in 0..helpers {
        let tx = &pool.workers[(first + k) % pool.workers.len()];
        // ワーカーが居なくなっていても、呼び出し元が残りを消化するので結果は変わらない。
        let _ = tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send(Arc::clone(&job));
    }
    drop(wait);
    if job.panicked.load(Ordering::Relaxed) {
        resume_unwind(Box::new("noiria-codec のワーカーで panic が発生しました"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_every_index_exactly_once() {
        for n in [0usize, 1, 2, 3, 4, 7, 64, 1000] {
            let hits: Vec<AtomicUsize> = (0..n).map(|_| AtomicUsize::new(0)).collect();
            for_each(n, |i| {
                hits[i].fetch_add(1, Ordering::Relaxed);
            });
            assert!(hits.iter().all(|h| h.load(Ordering::Relaxed) == 1), "n={n}");
        }
    }

    #[test]
    fn writes_into_borrowed_slices_are_visible_after_return() {
        let mut out = vec![0u32; 4096];
        let chunks: Vec<Mutex<&mut [u32]>> = out.chunks_mut(512).map(Mutex::new).collect();
        for_each(chunks.len(), |i| {
            for (k, v) in chunks[i].lock().unwrap().iter_mut().enumerate() {
                *v = (i * 512 + k) as u32;
            }
        });
        drop(chunks);
        assert!(out.iter().enumerate().all(|(k, &v)| v == k as u32));
    }

    #[test]
    fn concurrent_callers_do_not_deadlock() {
        std::thread::scope(|s| {
            for t in 0..12 {
                s.spawn(move || {
                    for round in 0..50 {
                        let sum = AtomicUsize::new(0);
                        for_each(4 + (t + round) % 5, |i| {
                            sum.fetch_add(i + 1, Ordering::Relaxed);
                        });
                        let n = 4 + (t + round) % 5;
                        assert_eq!(sum.load(Ordering::Relaxed), n * (n + 1) / 2);
                    }
                });
            }
        });
    }

    #[test]
    fn panic_in_task_is_propagated_after_all_tasks_finish() {
        let finished = AtomicUsize::new(0);
        let r = catch_unwind(AssertUnwindSafe(|| {
            for_each(8, |i| {
                if i == 3 {
                    panic!("boom");
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
                finished.fetch_add(1, Ordering::Relaxed);
            });
        }));
        assert!(r.is_err());
        assert_eq!(finished.load(Ordering::Relaxed), 7);
        // パニック後もプールは使える。
        let sum = AtomicUsize::new(0);
        for_each(4, |i| {
            sum.fetch_add(i, Ordering::Relaxed);
        });
        assert_eq!(sum.load(Ordering::Relaxed), 6);
    }

    #[test]
    fn nested_for_each_does_not_deadlock() {
        let total = AtomicUsize::new(0);
        for_each(16, |i| {
            for_each(8, |j| {
                total.fetch_add(i * 8 + j + 1, Ordering::Relaxed);
            });
        });
        assert_eq!(total.load(Ordering::Relaxed), 128 * 129 / 2);
    }
}
