use super::SrtpError::{Crypto, OutputFull, Replay};
use super::{RTCP_REPLAY_STATE_BYTES, RTP_REPLAY_STATE_BYTES, ReceiveAdmission, ReplayLimits};

const STREAM: u32 = 7;
const OTHER_STREAM: u32 = 11;

fn receive(rtp_streams: usize, rtcp_streams: usize) -> ReceiveAdmission {
    ReceiveAdmission::new(
        ReplayLimits {
            rtp_bytes: RTP_REPLAY_STATE_BYTES.saturating_mul(rtp_streams),
            rtcp_bytes: RTCP_REPLAY_STATE_BYTES.saturating_mul(rtcp_streams),
        },
        0,
    )
    .expect("receive admission")
}

#[test]
fn receive_admission_refused_authentication_does_not_commit() {
    let mut rx = receive(1, 1);
    let refuse_rtp = |_| Err::<u64, _>(Crypto);
    let refuse_rtcp = || Err::<(), _>(Crypto);

    // A new identity is not charged until authentication succeeds.
    assert_eq!(
        rx.admit_rtp(OTHER_STREAM, 100, false, refuse_rtp),
        Err(Crypto)
    );
    assert_eq!(rx.admit_rtcp(OTHER_STREAM, 100, refuse_rtcp), Err(Crypto));
    assert_eq!(rx.admit_rtp(STREAM, 10, false, Ok), Ok(10));
    assert_eq!(rx.admit_rtcp(STREAM, 10, || Ok(())), Ok(()));

    // A refused advance cannot evict history or promote the stream to reserved.
    assert_eq!(rx.admit_rtp(STREAM, 100, true, refuse_rtp), Err(Crypto));
    assert_eq!(rx.unreserved_rx, 1);
    assert_eq!(rx.admit_rtcp(STREAM, 100, refuse_rtcp), Err(Crypto));

    // The late hole is still in range, and refusing it does not spend it either.
    assert_eq!(rx.admit_rtp(STREAM, 9, false, refuse_rtp), Err(Crypto));
    assert_eq!(rx.admit_rtp(STREAM, 9, false, Ok), Ok(9));
    assert_eq!(rx.admit_rtcp(STREAM, 9, refuse_rtcp), Err(Crypto));
    assert_eq!(rx.admit_rtcp(STREAM, 9, || Ok(())), Ok(()));
    for sequence in [9, 10] {
        assert_eq!(
            rx.admit_rtp::<()>(STREAM, sequence, false, |_| panic!("already committed")),
            Err(Replay)
        );
        assert_eq!(
            rx.admit_rtcp::<()>(STREAM, u64::from(sequence), || panic!("already committed")),
            Err(Replay)
        );
    }
}

#[test]
fn receive_admission_scopes_are_independent() {
    // Each admission owner belongs to a distinct key context. No key material is used.
    let (mut first_key, mut second_key) = (receive(2, 2), receive(2, 2));
    for key in [&mut first_key, &mut second_key] {
        for stream in [STREAM, OTHER_STREAM] {
            assert_eq!(key.admit_rtp(stream, 10, false, Ok), Ok(10));
            assert_eq!(key.admit_rtcp(stream, 10, || Ok(())), Ok(()));
        }
    }

    // Spending one late index cannot spend it for a different protocol, SSRC, or key.
    assert_eq!(first_key.admit_rtp(STREAM, 9, false, Ok), Ok(9));
    assert_eq!(first_key.admit_rtp(STREAM, 9, false, Ok), Err(Replay));
    assert_eq!(first_key.admit_rtcp(STREAM, 9, || Ok(())), Ok(()));
    assert_eq!(first_key.admit_rtcp(STREAM, 9, || Ok(())), Err(Replay));
    assert_eq!(first_key.admit_rtp(OTHER_STREAM, 9, false, Ok), Ok(9));
    assert_eq!(first_key.admit_rtcp(OTHER_STREAM, 9, || Ok(())), Ok(()));
    assert_eq!(second_key.admit_rtp(STREAM, 9, false, Ok), Ok(9));
    assert_eq!(second_key.admit_rtcp(STREAM, 9, || Ok(())), Ok(()));
}

#[test]
fn receive_admission_rtp_retirement_releases_only_rtp_capacity() {
    let mut rx = receive(1, 1);
    assert_eq!(rx.admit_rtp(STREAM, 10, false, Ok), Ok(10));
    assert_eq!(rx.admit_rtcp(STREAM, 10, || Ok(())), Ok(()));
    assert_eq!(rx.admit_rtp(OTHER_STREAM, 10, false, Ok), Err(OutputFull));

    // The enclosing transport owns the SSRC fence; this releases its RTP window.
    rx.retire_ssrc(STREAM);
    assert!(!rx.rx_last.contains_key(&STREAM));
    assert_eq!(rx.admit_rtp(OTHER_STREAM, 10, false, Ok), Ok(10));
    assert_eq!(rx.admit_rtcp(STREAM, 10, || Ok(())), Err(Replay));
    assert_eq!(rx.admit_rtcp(OTHER_STREAM, 10, || Ok(())), Err(OutputFull));
}
