use super::*;
use net::{TcpListener, TcpStream, UdpSocket};
use std::{cell::RefCell, net::Ipv4Addr};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const A: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
const B: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2));

struct OnDrop(Rc<Cell<Option<IpAddr>>>);

impl Drop for OnDrop {
    fn drop(&mut self) {
        self.0.set(current_ip());
    }
}

#[test]
fn registered_hosts_exchange_stream_and_datagram() -> Result {
    let first = exchange()?;
    assert_eq!(current_ip(), None);
    assert_eq!(elapsed(), Duration::ZERO);
    assert_eq!(exchange()?, first);
    assert_eq!(first.len(), 3);
    assert_eq!(first.first(), Some(&Duration::from_millis(6)));
    assert_eq!(Config::default().kernel()?.retx_threshold, 1000);
    assert_eq!(
        Config {
            tick: Duration::from_millis(250),
            ..Config::default()
        }
        .kernel()?
        .retx_threshold,
        4
    );
    Ok(())
}

fn exchange() -> Result<Vec<Duration>> {
    let mut driver = Driver::new(Config::default(), [(B, Some("server".into())), (A, None)])?;
    assert_eq!(driver.lookup("server"), Some(B));
    assert_eq!(driver.lookup("missing"), None);
    let events = Rc::new(RefCell::new(Vec::new()));
    let server = Rc::clone(&events);
    driver.start(B, async move {
        let start = Instant::now();
        let listener = TcpListener::bind((B, 80)).await?;
        let udp = UdpSocket::bind((B, 80)).await?;
        let mut bytes = [0; 3];
        assert_eq!(udp.recv_from(&mut bytes).await?, (3, (A, 80).into()));
        assert_eq!(&bytes, b"udp");
        server.borrow_mut().push(elapsed());
        let (mut received, peer) = listener.accept().await?;
        assert_eq!(peer.ip(), A);
        received.read_exact(&mut bytes).await?;
        assert_eq!(&bytes, b"tcp");
        assert_eq!(
            start.elapsed(),
            elapsed().saturating_sub(Duration::from_millis(1))
        );
        server.borrow_mut().push(elapsed());
        Ok(())
    })?;
    let sender = Rc::clone(&events);
    let cancelled = Rc::new(Cell::new(None));
    let observed = Rc::clone(&cancelled);
    driver.start(A, async move {
        tokio::task::spawn_local(async move {
            let _guard = OnDrop(observed);
            std::future::pending::<()>().await;
        });
        let start = Instant::now();
        let child = tokio::spawn(async {
            assert_eq!(current_ip(), Some(A));
            let udp = UdpSocket::bind((A, 80)).await?;
            tokio::time::sleep(Duration::from_millis(5)).await;
            assert_eq!(current_ip(), Some(A));
            udp.send_to(b"udp", "server:80").await
        });
        assert_eq!(child.await??, 3);
        assert_eq!(start.elapsed(), Duration::from_millis(5));
        sender.borrow_mut().push(elapsed());
        let mut stream = TcpStream::connect("server:80").await?;
        stream.write_all(b"tcp").await?;
        Ok(())
    })?;
    for _ in 0..32 {
        if driver.step()? {
            break;
        }
    }
    assert!(elapsed() < Duration::from_millis(32));
    drop(driver);
    assert_eq!(cancelled.get(), Some(A));
    let trace = events.borrow().clone();
    Ok(trace)
}

#[test]
fn directed_outage_release_and_rebind_fence_old_flights() -> Result {
    const C: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 3));
    let ms = Duration::from_millis;
    let mut driver = Driver::new(
        Config {
            seed: 17,
            packets_per_path: 1,
            stop: ms(12),
            ..Config::default()
        },
        [(A, None), (B, None), (C, None)],
    )?;
    let seen = Rc::new(RefCell::new(Vec::new()));
    for (ip, peer) in [(A, B), (B, A)] {
        let seen = Rc::clone(&seen);
        driver.serve(ip, move || {
            let seen = Rc::clone(&seen);
            async move {
                let socket = UdpSocket::bind((ip, 80)).await?;
                socket.send_to(&[1], (peer, 80)).await?;
                let mut buf = [0; 1];
                loop {
                    let (_, src) = socket.recv_from(&mut buf).await?;
                    seen.borrow_mut().push((ip, buf[0]));
                    if buf == [2] {
                        socket.send_to(&[3], (src.ip(), 80)).await?;
                    }
                }
            }
        })?;
    }
    driver.start(C, async move {
        let socket = UdpSocket::bind((C, 80)).await?;
        socket.send_to(&[2], (A, 80)).await?;
        socket.send_to(&[9], (A, 80)).await?;
        tokio::time::sleep(ms(10)).await;
        Ok(())
    })?;
    set_path(A, B, Path::Held)?;
    set_path(A, C, Path::Partitioned)?;
    driver.step()?;
    driver.step()?;
    assert_eq!(&*seen.borrow(), &[(A, 1), (A, 2)]);
    assert_eq!(driver.counters()?.dropped, 2);
    set_path(A, B, Path::Open)?;
    driver.step()?;
    assert_eq!(seen.borrow().last(), Some(&(B, 1)));

    set_path(A, C, Path::Open)?;
    driver.latency(B, A, ms(4)..=ms(6))?;
    driver.latency(A, B, ms(4)..=ms(6))?;
    driver.bounce(A)?;
    driver.bounce(B)?;
    driver.step()?;
    assert_eq!(
        driver.udp_flights(A, (B, 80).into())?,
        [((A, 80).into(), (B, 80).into())]
    );
    assert_eq!(driver.udp_flights(B, (A, 80).into())?.len(), 1);
    driver.crash(B)?;
    assert_eq!(driver.counters()?.dropped, 4);
    driver.latency(B, A, ms(0)..=ms(0))?;
    driver.bounce(B)?;
    driver.run()?;
    assert_eq!(&*seen.borrow(), &[(A, 1), (A, 2), (B, 1), (A, 1)]);
    assert_eq!(driver.counters()?.delivered, 4);
    driver.step()?;
    assert!(driver.step().is_err());
    Ok(())
}
