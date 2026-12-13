//! Session access to negotiated RTP resources.
use super::*;

impl<R: SessionRuntime> Session<R> {
    pub fn transceivers(
        &mut self,
        peer: SessionPeerId,
    ) -> Result<Vec<SessionTransceiverId>, PeerError> {
        self.check_open()?;
        let values = self.peer(peer)?.transceivers()?;
        values
            .into_iter()
            .map(|v| self.insert_transceiver(peer, v))
            .collect()
    }
    /// Actual negotiated SDK MID for this transceiver. It remains absent until
    /// native description application associates the transceiver with an m-line.
    pub fn transceiver_mid(
        &mut self,
        transceiver: SessionTransceiverId,
    ) -> Result<Option<String>, PeerError> {
        self.check_open()?;
        Ok(self
            .transceivers
            .get(&transceiver)
            .ok_or_else(missing)?
            .value
            .value
            .mid())
    }

    pub fn receiver_native_id(
        &mut self,
        receiver: SessionReceiverId,
    ) -> Result<Vec<u8>, PeerError> {
        Ok(self
            .receivers
            .get(&receiver)
            .ok_or_else(missing)?
            .value
            .id_bytes())
    }
    pub fn receiver_media_type(
        &mut self,
        receiver: SessionReceiverId,
    ) -> Result<crate::MediaType, PeerError> {
        Ok(self
            .receivers
            .get(&receiver)
            .ok_or_else(missing)?
            .value
            .media_type())
    }
}
