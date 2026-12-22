use aws_lc_rs::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use pulsebeam_core::identity::MAX_APPLICATION_NAME_BYTES;
use sha3::{Digest, Sha3_256};

use super::{
    CURSOR_LIFETIME, CatalogCut, Instant, ParticipantId, Position, Scope,
    responders::ReadyRevision, wire,
};

const DOMAIN: &[u8] = b"pulsebeam/catalog-page-cursor/v1\0";
const BODY_BYTES: usize = 8 + 8 + 2 + 32 + 1 + MAX_APPLICATION_NAME_BYTES;
pub(super) const MAX_BYTES: usize = NONCE_LEN + BODY_BYTES + 16;
const STALE: wire::FailureCode = wire::FailureCode::ResourceGone;

pub(super) struct Codec {
    epoch: Instant,
    key: LessSafeKey,
    serial: u64,
}

pub(super) struct Resume {
    pub(super) position: Position,
    coverage: [u8; 32],
    expires_at: u64,
}

impl Codec {
    pub(super) fn new(
        now: Instant,
        entropy: &mut impl rand::CryptoRng,
    ) -> Result<Self, wire::FailureCode> {
        let mut seed = [0; 32];
        entropy.fill_bytes(&mut seed);
        let key =
            UnboundKey::new(&AES_256_GCM, &seed).map_err(|_| wire::FailureCode::InternalFailure)?;
        Ok(Self {
            epoch: now,
            key: LessSafeKey::new(key),
            serial: 0,
        })
    }

    pub(super) fn issue(
        &mut self,
        scope: &Scope,
        cut: &CatalogCut,
        position: &Position,
        now: Instant,
    ) -> Result<Vec<u8>, wire::FailureCode> {
        let expires_at = self.tick(now.checked_add(CURSOR_LIFETIME).ok_or(STALE)?)?;
        let after = position.after.as_deref().unwrap_or_default();
        if after.len() > MAX_APPLICATION_NAME_BYTES || cut.coverage.partial() {
            return Err(STALE);
        }
        self.serial = self
            .serial
            .checked_add(1)
            .ok_or(wire::FailureCode::CapacityExceeded)?;
        let mut nonce = [0; NONCE_LEN];
        nonce
            .get_mut(4..)
            .ok_or(STALE)?
            .copy_from_slice(&self.serial.to_be_bytes());
        // Padding prevents the identity of an undisclosed scan position leaking through length.
        let mut body = Vec::with_capacity(
            BODY_BYTES
                .checked_add(self.key.algorithm().tag_len())
                .ok_or(STALE)?,
        );
        body.extend_from_slice(&expires_at.to_be_bytes());
        body.extend_from_slice(&position.view_revision.to_be_bytes());
        body.extend_from_slice(
            &u16::try_from(position.rows)
                .map_err(|_| STALE)?
                .to_be_bytes(),
        );
        body.extend_from_slice(&coverage(cut));
        body.push(u8::try_from(after.len()).map_err(|_| STALE)?);
        body.extend_from_slice(after.as_bytes());
        body.resize(BODY_BYTES, 0);
        self.key
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(transcript(
                    scope,
                    cut.connection.as_bytes(),
                    cut.authorization,
                )?),
                &mut body,
            )
            .map_err(|_| wire::FailureCode::InternalFailure)?;
        let mut token = Vec::with_capacity(MAX_BYTES);
        token.extend_from_slice(&nonce);
        token.extend_from_slice(&body);
        Ok(token)
    }

    pub(super) fn open(
        &self,
        scope: &Scope,
        connection: &[u8; 16],
        authorization: u64,
        token: &[u8],
        now: Instant,
    ) -> Result<Resume, wire::FailureCode> {
        if token.len() != MAX_BYTES {
            return Err(STALE);
        }
        let (&nonce, ciphertext) = token.split_first_chunk::<NONCE_LEN>().ok_or(STALE)?;
        let mut body = ciphertext.to_vec();
        let body = self
            .key
            .open_in_place(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(transcript(scope, connection, authorization)?),
                &mut body,
            )
            .map_err(|_| STALE)?;
        let (expires, body) = body.split_first_chunk::<8>().ok_or(STALE)?;
        let expires_at = u64::from_be_bytes(*expires);
        let (revision, body) = body.split_first_chunk::<8>().ok_or(STALE)?;
        let view_revision = u64::from_be_bytes(*revision);
        let (rows, body) = body.split_first_chunk::<2>().ok_or(STALE)?;
        let (&coverage, body) = body.split_first_chunk::<32>().ok_or(STALE)?;
        let (&length, after) = body.split_first().ok_or(STALE)?;
        let after = after.get(..usize::from(length)).ok_or(STALE)?;
        let after = if after.is_empty() {
            None
        } else {
            let after = std::str::from_utf8(after).map_err(|_| STALE)?;
            ParticipantId::new(after).map_err(|_| STALE)?;
            Some(after.to_owned())
        };
        let resume = Resume {
            position: Position {
                after,
                rows: usize::from(u16::from_be_bytes(*rows)),
                view_revision,
            },
            coverage,
            expires_at,
        };
        resume.require_current(self, now, None)?;
        Ok(resume)
    }

    fn tick(&self, now: Instant) -> Result<u64, wire::FailureCode> {
        u64::try_from(now.duration_since(self.epoch).as_micros()).map_err(|_| STALE)
    }
}

impl Resume {
    pub(super) fn require_current(
        &self,
        codec: &Codec,
        now: Instant,
        cut: Option<&CatalogCut>,
    ) -> Result<(), wire::FailureCode> {
        if self.expires_at <= codec.tick(now)?
            || cut.is_some_and(|cut| coverage(cut) != self.coverage)
        {
            return Err(STALE);
        }
        Ok(())
    }
}

fn transcript(
    scope: &Scope,
    connection: &[u8; 16],
    authorization: u64,
) -> Result<Vec<u8>, wire::FailureCode> {
    let mut aad = Vec::new();
    aad.extend_from_slice(DOMAIN);
    aad.extend_from_slice(connection);
    aad.extend_from_slice(scope.project.as_bytes());
    aad.extend_from_slice(&authorization.to_be_bytes());
    aad.extend_from_slice(&scope.query.to_be_bytes());
    aad.push(super::ORDERING_VERSION);
    for value in [scope.endpoint.as_str(), &scope.room] {
        aad.push(u8::try_from(value.len()).map_err(|_| STALE)?);
        aad.extend_from_slice(value.as_bytes());
    }
    Ok(aad)
}

fn coverage(cut: &CatalogCut) -> [u8; 32] {
    let mut hash = Sha3_256::new();
    let local = cut.coverage.local;
    hash.update(local.presence.to_be_bytes());
    hash.update(local.publications.to_be_bytes());
    if let Some(revision) = cut.member {
        hash.update(revision.to_be_bytes());
    }
    for ((peer, boot), revision) in &cut.coverage.peers {
        hash.update(peer.as_bytes());
        hash.update(boot.get().to_be_bytes());
        match revision {
            Some(ReadyRevision::Catalog {
                declaration,
                catalog,
            }) => {
                hash.update([1]);
                // Each continuation establishes a fresh scoped interest. Bind the
                // stable association and catalog revision, not its request-local IDs.
                hash.update(declaration.stream.get().to_be_bytes());
                hash.update(catalog.presence.to_be_bytes());
                hash.update(catalog.publications.to_be_bytes());
            }
            Some(ReadyRevision::Empty { stream, .. }) => {
                hash.update([2]);
                hash.update(stream.get().to_be_bytes());
            }
            None => hash.update([0]),
        }
    }
    hash.finalize().into()
}
