use super::*;
use pulsebeam_runtime::{
    rt::{DataExecutor, ExecutionConfig},
    sync::CancellationToken,
};
use std::num::NonZeroUsize;

#[test]
fn selection_balances_pending_residents_and_rolls_back_exactly_one_reservation() {
    pulsebeam_runtime::testing::run_local(
        pulsebeam_runtime::testing::test_host_ip("192.168.250.104"),
        async {
            let executor = DataExecutor::new(
                ExecutionConfig::on_current_runtime(
                    NonZeroUsize::new(2).unwrap(),
                    NonZeroUsize::MIN,
                ),
                CancellationToken::new(),
            )
            .await
            .unwrap();
            let mut admissions = Admissions::new(executor.runnable_registrar(), vec![0, 1]);
            let (left, left_hold) = admissions.reserve(None).unwrap();
            let (right, right_hold) = admissions.reserve(None).unwrap();
            assert_eq!(
                (left, right),
                (RoutePartition::new(0), RoutePartition::new(1))
            );
            assert_eq!(
                admissions.reserve(None).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            drop(right_hold);
            assert_eq!(
                admissions.reserve(Some(0)).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            let (shard, right_again) = admissions.reserve(None).unwrap();
            assert_eq!(shard, right);
            drop(left_hold);
            drop(right_again);
            assert_eq!(admissions.reserve(None).unwrap().0, left);
            let (_, left_again) = admissions.reserve(Some(0)).unwrap();
            drop(left_again);
            assert_eq!(admissions.reserve(None).unwrap().0, right);
            executor.finish().await.unwrap();
        },
    );
}
