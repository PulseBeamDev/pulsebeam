#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::string_slice,
    clippy::indexing_slicing
)] // test / simulation support
use std::{future::Future, net::IpAddr};

#[cfg(feature = "sim")]
pub use crate::rt::migration_ownership::{MoveStamp, Runnable};

/// Compare the hosting thread's policy and nice value without assuming
/// which scheduling settings the test runner inherited.
#[cfg(target_os = "linux")]
pub fn thread_scheduling() -> impl Eq + std::fmt::Debug {
    (
        thread_priority::thread_schedule_policy().expect("read thread scheduling policy"),
        rustix::process::getpriority_process(None).expect("read thread nice value"),
    )
}

pub fn test_host_ip(sim_host_ip: &str) -> IpAddr {
    #[cfg(feature = "sim")]
    {
        sim_host_ip.parse().expect("valid sim host ip")
    }

    #[cfg(not(feature = "sim"))]
    {
        use std::net::Ipv4Addr;

        let _ = sim_host_ip;
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    }
}

pub fn run_local<Fut>(host_ip: IpAddr, test: Fut)
where
    Fut: Future<Output = ()> + 'static,
{
    #[cfg(feature = "sim")]
    {
        let mut sim = pulsebeam_sim_net::Config::default()
            .hosts([host_ip])
            .unwrap();
        sim.start(host_ip, async move {
            test.await;
            Ok(())
        })
        .unwrap();
        sim.run().unwrap();
    }

    #[cfg(not(feature = "sim"))]
    {
        let _ = host_ip;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap_or_else(|err| crate::fatal!("test runtime unavailable: {err}"));
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, test);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, rc::Rc};

    #[crate::test(start_paused = true, crate = "crate::__harness")]
    async fn facade_timers_share_the_paused_clock() {
        let start = crate::time::Instant::now();
        let (sender, receiver) = crate::sync::oneshot::channel();
        crate::task::spawn(async move {
            crate::time::sleep(crate::time::Duration::from_secs(2)).await;
            sender.send(crate::time::Instant::now()).unwrap();
        });
        let observed = receiver.await.unwrap();
        assert_eq!(
            observed.duration_since(start),
            crate::time::Duration::from_secs(2)
        );
    }

    #[test]
    fn local_future_completes_after_yielding() {
        let completed = Rc::new(Cell::new(false));
        let observed = Rc::clone(&completed);
        run_local(test_host_ip("192.168.250.13"), async move {
            tokio::task::yield_now().await;
            completed.set(true);
        });
        assert!(observed.get());
    }
}
