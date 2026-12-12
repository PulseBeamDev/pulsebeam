use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{Request, Response, body::Incoming, service::service_fn};
use hyper_util::rt::TokioIo;

use super::http_client::create_http_client;
use pulsebeam_runtime::net::tcp::{TcpListener, TcpStream};
use pulsebeam_sim_net::{Config, Driver, Path, set_pair};
use std::{
    net::{IpAddr, Ipv4Addr},
    num::NonZeroUsize,
};

const SERVER: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
const CLIENT: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2));

fn network(tcp_window: Option<NonZeroUsize>) -> std::io::Result<Driver> {
    Driver::new(
        Config {
            seed: 0x7c9,
            tcp_window,
            ..Config::default()
        },
        [(SERVER, Some("server".into())), (CLIENT, None)],
    )
}

#[test]
fn pooled_http_post_survives_partition_without_duplicate_admission() {
    let _clocks = crate::sim_clock::SimClocksGuard::init();
    let connections = Arc::new(AtomicUsize::new(0));
    let admissions = Arc::new(AtomicUsize::new(0));
    let mut sim = network(None).unwrap();
    let accepted = connections.clone();
    let admitted = admissions.clone();
    sim.serve(SERVER, move || {
        let accepted = accepted.clone();
        let admitted = admitted.clone();
        async move {
            let listener = TcpListener::bind((SERVER, 80).into()).await?;
            loop {
                let (stream, _) = listener.accept().await?;
                accepted.fetch_add(1, Ordering::SeqCst);
                let admitted = admitted.clone();
                tokio::spawn(async move {
                    hyper::server::conn::http1::Builder::new()
                        .serve_connection(
                            TokioIo::new(stream),
                            service_fn(move |request: Request<Incoming>| {
                                let admitted = admitted.clone();
                                async move {
                                    let post = request.method() == http::Method::POST;
                                    let body = request.into_body().collect().await?.to_bytes();
                                    if post {
                                        assert_eq!(body.as_ref(), b"one admission");
                                        admitted.fetch_add(1, Ordering::SeqCst);
                                    }
                                    Ok::<_, hyper::Error>(Response::new(Full::new(
                                        Bytes::from_static(b"ok"),
                                    )))
                                }
                            }),
                        )
                        .await
                        .unwrap();
                });
            }
        }
    })
    .unwrap();
    sim.start(CLIENT, async move {
        let http = create_http_client();
        let request = |method| {
            http::Request::builder()
                .method(method)
                .uri("http://server:80/")
                .body(b"one admission".to_vec())
                .unwrap()
        };
        http.execute(request(http::Method::GET)).await.unwrap();
        tokio::task::yield_now().await;
        set_pair(CLIENT, SERVER, Path::Partitioned)?;
        let post = async {
            let response = http.execute(request(http::Method::POST)).await.unwrap();
            assert_eq!(response.status(), http::StatusCode::OK);
            assert_eq!(response.body(), b"ok");
        };
        let repair = async {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            assert_eq!(admissions.load(Ordering::SeqCst), 0);
            set_pair(CLIENT, SERVER, Path::Open).unwrap();
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(post, repair);
        })
        .await
        .expect("established TCP did not retransmit the POST after repair");
        assert_eq!(
            connections.load(Ordering::SeqCst),
            1,
            "POST bypassed the pooled connection"
        );
        assert_eq!(
            admissions.load(Ordering::SeqCst),
            1,
            "POST was admitted more than once"
        );
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
}

#[test]
fn retransmitted_fin_drains_after_receive_backpressure() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let _clocks = crate::sim_clock::SimClocksGuard::init();
    const PAYLOAD: &[u8] = b"ordered exactly once";
    let mut sim = network(NonZeroUsize::new(PAYLOAD.len())).unwrap();
    sim.start(SERVER, async {
        let listener = TcpListener::bind((SERVER, 80).into()).await?;
        let (mut stream, _) = listener.accept().await?;
        // Leave the byte window full for longer than the retransmission interval.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let mut bytes = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut bytes)).await??;
        assert_eq!(bytes, PAYLOAD);
        Ok(())
    })
    .unwrap();
    sim.start(CLIENT, async {
        let mut stream = TcpStream::connect("server:80").await?;
        stream.write_all(PAYLOAD).await?;
        stream.shutdown().await?;
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
}
