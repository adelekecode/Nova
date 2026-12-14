//! Doing several things at the same time.

use futures_util::future::join_all;
use tokio::sync::Semaphore;

/// Waits for all futures at the same time, but for at most `limit` at once. The results are in the same order.
pub async fn together<F: Future>(limit: usize, futures: Vec<F>) -> Vec<F::Output> {
    let places = &Semaphore::new(limit);
    let futures = futures.into_iter().map(|future| async move {
        // This can't fail, because nobody closes it.
        let _place = places.acquire().await;
        future.await
    });
    join_all(futures).await
}

#[cfg(test)]
mod tests {
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };

    use super::*;

    #[tokio::test]
    async fn only_some_run_at_once_and_the_order_stays() {
        let (running, most) = (&AtomicUsize::new(0), &AtomicUsize::new(0));
        let futures = (0..10_u64).map(|number| async move {
            let now = running.fetch_add(1, Ordering::SeqCst) + 1;
            most.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(10 - number)).await;
            running.fetch_sub(1, Ordering::SeqCst);
            number
        });
        let results = together(3, futures.collect()).await;
        assert_eq!(results, (0..10).collect::<Vec<_>>());
        assert_eq!(most.load(Ordering::SeqCst), 3);
    }
}
