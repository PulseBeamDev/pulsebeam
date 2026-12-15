/// Catalog revision at publication admission, stable until withdrawal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PublicationLifetime(pub(crate) u64);

slotmap::new_key_type! {
    pub struct DownstreamSlotKey;
}
