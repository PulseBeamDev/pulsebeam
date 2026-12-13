use pulsebeam_webrtc_sys::*;
use std::{
    collections::HashMap,
    thread,
    time::{Duration, Instant},
};

#[derive(Default)]
pub struct Call {
    operations: HashMap<(SessionPeerId, OperationId), Option<SessionDescription>>,
    gathered: [bool; 2],
    connected: [bool; 2],
    pub audio: Option<SessionReceiverId>,
    pub audio_arrivals: Vec<SessionReceiverId>,
    pub all_audio: Vec<(usize, SessionReceiverId, SessionTransceiverId)>,
    pub video: Option<SessionReceiverId>,
}
impl Call {
    pub fn drain(&mut self, session: &mut Session, peers: [SessionPeerId; 2]) {
        for (index, peer) in peers.into_iter().enumerate() {
            while let Some(event) = session.try_peer_event(peer).unwrap() {
                match event {
                    SessionEvent::OperationComplete(done) => {
                        self.operations
                            .insert((peer, done.operation_id), done.result.unwrap());
                    }
                    SessionEvent::Track {
                        receiver,
                        transceiver,
                    } => match session.receiver_media_type(receiver).unwrap() {
                        MediaType::Audio => {
                            self.all_audio.push((index, receiver, transceiver));
                            if index == 1 {
                                self.audio = Some(receiver);
                                self.audio_arrivals.push(receiver);
                            }
                        }
                        MediaType::Video if index == 1 => self.video = Some(receiver),
                        MediaType::Video => {}
                        kind => panic!("unexpected track kind: {kind:?}"),
                    },
                    SessionEvent::IceGatheringStateChanged(IceGatheringState::Complete) => {
                        self.gathered[index] = true
                    }
                    SessionEvent::ConnectionStateChanged(ConnectionState::Connected) => {
                        self.connected[index] = true
                    }
                    _ => {}
                }
            }
        }
    }
    fn finish(
        &mut self,
        session: &mut Session,
        peers: [SessionPeerId; 2],
        peer: SessionPeerId,
        operation: OperationId,
    ) -> Option<SessionDescription> {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            self.drain(session, peers);
            if let Some(result) = self.operations.remove(&(peer, operation)) {
                return result;
            }
            assert!(
                Instant::now() < deadline,
                "native operation did not complete"
            );
            thread::yield_now();
        }
    }
    fn gather(
        &mut self,
        session: &mut Session,
        peers: [SessionPeerId; 2],
        index: usize,
        description: SessionDescription,
    ) -> SessionDescription {
        let operation = session
            .set_local_description(peers[index], description)
            .unwrap();
        self.finish(session, peers, peers[index], operation);
        let deadline = Instant::now() + Duration::from_secs(15);
        while !self.gathered[index] {
            self.drain(session, peers);
            assert!(Instant::now() < deadline, "ICE gathering did not complete");
            thread::yield_now();
        }
        let descriptions = session.descriptions(peers[index]).unwrap();
        descriptions
            .pending_local
            .or(descriptions.current_local)
            .unwrap()
    }
    pub fn negotiate(&mut self, session: &mut Session, peers: [SessionPeerId; 2]) {
        self.offer(session, peers);
        let answer = self.answer(session, peers, |_| {});
        self.connect(session, peers, answer);
    }
    pub fn offer(&mut self, session: &mut Session, peers: [SessionPeerId; 2]) {
        let operation = session.create_offer(peers[0]).unwrap();
        let offer = self.finish(session, peers, peers[0], operation).unwrap();
        let offer = self.gather(session, peers, 0, offer);
        let operation = session.set_remote_description(peers[1], offer).unwrap();
        self.finish(session, peers, peers[1], operation);
    }
    pub fn answer(
        &mut self,
        session: &mut Session,
        peers: [SessionPeerId; 2],
        configure: impl FnOnce(&mut String),
    ) -> SessionDescription {
        let operation = session.create_answer(peers[1]).unwrap();
        let mut answer = self.finish(session, peers, peers[1], operation).unwrap();
        configure(&mut answer.sdp);
        self.gather(session, peers, 1, answer)
    }
    pub fn connect(
        &mut self,
        session: &mut Session,
        peers: [SessionPeerId; 2],
        answer: SessionDescription,
    ) {
        let operation = session.set_remote_description(peers[0], answer).unwrap();
        self.finish(session, peers, peers[0], operation);
        let deadline = Instant::now() + Duration::from_secs(15);
        while self.connected != [true; 2] {
            self.drain(session, peers);
            assert!(Instant::now() < deadline, "native peers did not connect");
            thread::yield_now();
        }
    }
}
