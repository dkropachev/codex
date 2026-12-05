use super::*;

#[tokio::test(start_paused = true)]
async fn budget_bounds_concurrency_and_reconnect_rate() {
    let budget = HandshakeBudget::default();
    let permits = (0..MAX_CONCURRENT_HANDSHAKES)
        .map(|_| budget.try_admit().unwrap())
        .collect::<Vec<_>>();
    assert!(budget.try_admit().is_none());
    drop(permits);
    for _ in MAX_CONCURRENT_HANDSHAKES..MAX_HANDSHAKES_PER_SECOND {
        drop(budget.try_admit().unwrap());
    }
    assert!(budget.try_admit().is_none());
    tokio::time::advance(HANDSHAKE_WINDOW).await;
    assert!(budget.try_admit().is_some());
}
