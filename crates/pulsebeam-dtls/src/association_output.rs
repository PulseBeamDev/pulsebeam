#[derive(Clone, Copy)]
pub(super) enum ExportPolicy<P> {
    Disabled,
    Negotiated,
    Exact(P),
}

pub(super) enum Delivery<B, T> {
    Datagram(B),
    Application(B),
    Timeout(T),
    BufferTooSmall { needed: usize },
}

pub(super) enum EngineResult<B, T, M, P> {
    Deliver(Delivery<B, T>),
    PeerPin { matched: bool },
    HandshakeComplete,
    SrtpExport(M, P),
    CloseNotify,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Rejection {
    PeerMismatch,
    NotConnected,
    WrongSrtpProfile,
    UnsupportedOutput,
}

pub(super) enum Effect<B, T, M, P> {
    Deliver(Delivery<B, T>),
    Connected,
    Export(M, P),
    Progress,
    Closed,
}

pub(super) struct AssociationOutput<M, P> {
    policy: ExportPolicy<P>,
    open: Option<Open<M, P>>,
}

struct Open<M, P> {
    peer_verified: bool,
    handshake_complete: bool,
    profile: Option<P>,
    pending: Option<M>,
}

impl<M, P> Open<M, P> {
    fn ready(&self, policy: ExportPolicy<P>) -> bool {
        self.peer_verified
            && self.handshake_complete
            && (matches!(policy, ExportPolicy::Disabled) || self.profile.is_some())
    }
}

impl<M, P: Copy + PartialEq> AssociationOutput<M, P> {
    pub(super) fn new(policy: ExportPolicy<P>) -> Self {
        Self {
            policy,
            open: Some(Open {
                peer_verified: false,
                handshake_complete: false,
                profile: None,
                pending: None,
            }),
        }
    }

    pub(super) fn is_connected(&self) -> bool {
        self.open
            .as_ref()
            .is_some_and(|open| open.ready(self.policy))
    }

    pub(super) fn negotiated_srtp_profile(&self) -> Option<P> {
        self.open
            .as_ref()
            .filter(|open| open.ready(self.policy))
            .and_then(|open| open.profile)
    }

    pub(super) fn close(&mut self) {
        self.open = None;
    }

    pub(super) fn poll<B, T>(
        &mut self,
        next: impl FnOnce() -> Result<EngineResult<B, T, M, P>, Rejection>,
    ) -> Result<Effect<B, T, M, P>, Rejection> {
        let Some(open) = &mut self.open else {
            return Ok(Effect::Closed);
        };
        let was_connected = open.ready(self.policy);
        // Connected is emitted by the transition poll. Drain its exporter on
        // the next poll, before pulling another event from the engine.
        if was_connected
            && let Some(profile) = open.profile
            && let Some(material) = open.pending.take()
        {
            return Ok(Effect::Export(material, profile));
        }
        let result = Self::fold(self.policy, open, was_connected, next());
        if matches!(result, Err(_) | Ok(Effect::Closed)) {
            self.close();
        }
        result
    }

    fn fold<B, T>(
        policy: ExportPolicy<P>,
        open: &mut Open<M, P>,
        was_connected: bool,
        event: Result<EngineResult<B, T, M, P>, Rejection>,
    ) -> Result<Effect<B, T, M, P>, Rejection> {
        match event? {
            EngineResult::Deliver(delivery) => {
                if matches!(delivery, Delivery::Application(_)) && !was_connected {
                    return Err(Rejection::NotConnected);
                }
                return Ok(Effect::Deliver(delivery));
            }
            EngineResult::PeerPin { matched: true } => open.peer_verified = true,
            EngineResult::PeerPin { matched: false } => return Err(Rejection::PeerMismatch),
            EngineResult::HandshakeComplete => open.handshake_complete = true,
            EngineResult::SrtpExport(material, profile) => {
                if !matches!(policy, ExportPolicy::Disabled) {
                    if let ExportPolicy::Exact(required) = policy
                        && profile != required
                    {
                        return Err(Rejection::WrongSrtpProfile);
                    }
                    if open.profile.is_some() {
                        return Err(Rejection::UnsupportedOutput);
                    }
                    open.profile = Some(profile);
                    open.pending = Some(material);
                }
            }
            EngineResult::CloseNotify => return Ok(Effect::Closed),
        }
        Ok(if !was_connected && open.ready(policy) {
            Effect::Connected
        } else {
            Effect::Progress
        })
    }
}
