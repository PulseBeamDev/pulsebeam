//! Load a complete member's TLS inputs before opening any Fabric sockets.
use super::{Adjacency, Id, NodeId, Plan, session};
use crate::cluster::config::read_identity_file;
use anyhow::{Context, Result, ensure};
use rustls::{
    RootCertStore,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
};
use serde::Deserialize;
use std::{collections::BTreeMap, path::PathBuf};
use zeroize::Zeroizing;

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Credentials {
    pub router: Id,
    pub certificate_pem: PathBuf,
    pub private_key_pem: PathBuf,
    pub peer_ca_pem: PathBuf,
}

impl Plan {
    /// Host startup only. All incident links of a logical router share its
    /// leaf and trust store; each peer pin comes from the validated roster.
    pub(in crate::cluster::fabric) fn prepare(
        &self,
        member: NodeId,
        credentials: &[Credentials],
    ) -> Result<BTreeMap<Id, BTreeMap<Id, Adjacency>>> {
        let mut files = BTreeMap::new();
        for input in credentials {
            ensure!(
                files.insert(input.router, input).is_none(),
                "duplicate Fabric credentials"
            );
        }
        let mut prepared = BTreeMap::new();
        for local in self.routers.values().filter(|r| r.member == member) {
            let neighbors = prepared.entry(local.id).or_insert_with(BTreeMap::new);
            let mut peers = self
                .links
                .range(
                    (local.id, Id(std::num::NonZeroU64::MIN))
                        ..=(local.id, Id(std::num::NonZeroU64::MAX)),
                )
                .peekable();
            if peers.peek().is_none() {
                continue;
            }
            let input = files
                .remove(&local.id)
                .context("missing local Fabric credentials")?;
            let chain =
                CertificateDer::pem_slice_iter(&read_identity_file(&input.certificate_pem)?)
                    .collect::<Result<Vec<_>, _>>()?;
            let pem = Zeroizing::new(read_identity_file(&input.private_key_pem)?);
            let mut keys = PrivateKeyDer::pem_slice_iter(&pem);
            let key = keys.next().context("missing Fabric private key")??;
            ensure!(keys.next().is_none(), "multiple Fabric private keys");
            let mut roots = RootCertStore::empty();
            for certificate in
                CertificateDer::pem_slice_iter(&read_identity_file(&input.peer_ca_pem)?)
            {
                roots.add(certificate?)?;
            }
            for (&(_, remote), _) in peers {
                let peer = self.routers.get(&remote).context("unknown Fabric peer")?;
                let identity = session::Identity {
                    chain: chain.clone(),
                    key: key.clone_key(),
                    roots: roots.clone(),
                    peer_leaf: peer.certificate_der.clone(),
                };
                neighbors.insert(remote, self.adjacency(local.id, remote, identity)?);
            }
        }
        ensure!(!prepared.is_empty(), "unconfigured Fabric member");
        ensure!(files.is_empty(), "unused or nonlocal Fabric credentials");
        Ok(prepared)
    }
}
