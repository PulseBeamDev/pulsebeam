#[cfg(target_arch = "wasm32")]
use super::{Agent, new_ffi_object};
use super::{Arc, LocalDataTrack, RemoteDataTrack, WebAgentError, ffi};

#[uniffi::export]
impl LocalDataTrack {
    #[uniffi::method(default(options = None))]
    pub fn publish_packets(
        &self,
        options: Option<ffi::PacketPublishOptions>,
    ) -> Result<Arc<PacketPublication>, WebAgentError> {
        #[cfg(target_arch = "wasm32")]
        {
            let intent = options
                .unwrap_or_default()
                .publication(self.label.clone())?;
            PacketPublication::open(&self.agent, intent)
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = options;
            Err(super::super::browser_required())
        }
    }
}

#[uniffi::export]
impl RemoteDataTrack {
    #[uniffi::method(default(decode_target = None))]
    pub fn subscribe_packets(
        &self,
        decode_target: Option<u32>,
    ) -> Result<Arc<PacketSubscription>, WebAgentError> {
        #[cfg(target_arch = "wasm32")]
        {
            PacketSubscription::open(
                &self.agent,
                agent_core::PacketIntent::Subscribe(agent_core::OpaqueSubscription {
                    source: self.selector.clone(),
                    decode_target,
                }),
            )
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = decode_target;
            Err(super::super::browser_required())
        }
    }
}

macro_rules! packet_handle {
    ($name:ident) => {
        #[derive(uniffi::Object)]
        pub struct $name {
            #[cfg(target_arch = "wasm32")]
            agent: Arc<Agent>,
            #[cfg(target_arch = "wasm32")]
            owner: u64,
            #[cfg(target_arch = "wasm32")]
            closed: std::cell::Cell<bool>,
        }

        #[cfg(target_arch = "wasm32")]
        impl $name {
            fn open(
                agent: &Arc<Agent>,
                intent: agent_core::PacketIntent,
            ) -> Result<Arc<Self>, WebAgentError> {
                let owner = agent
                    .runtime
                    .claim_owner(agent_core::ResourceCommand::OpenPackets { intent })?;
                Ok(new_ffi_object(Self {
                    agent: agent.clone(),
                    owner,
                    closed: std::cell::Cell::new(false),
                }))
            }
        }

        #[uniffi::export]
        impl $name {
            pub async fn next(&self) -> Result<Option<agent_core::PacketEvent>, WebAgentError> {
                #[cfg(target_arch = "wasm32")]
                {
                    Ok(self
                        .agent
                        .runtime
                        .next_packet(self.owner, &self.closed)
                        .await?)
                }
                #[cfg(not(target_arch = "wasm32"))]
                Err(super::super::browser_required())
            }

            pub async fn close(&self) -> Result<(), WebAgentError> {
                #[cfg(target_arch = "wasm32")]
                if !self.closed.get() {
                    self.agent.runtime.release_media_owner(self.owner)?;
                    self.closed.set(true);
                }
                Ok(())
            }
        }
    };
}

packet_handle!(PacketPublication);
packet_handle!(PacketSubscription);

#[uniffi::export]
impl PacketPublication {
    /// None means local admission. A later Write event reports host submission.
    pub fn submit(
        &self,
        packet: agent_core::PacketPayload,
    ) -> Result<Option<ffi::RejectedPacket>, WebAgentError> {
        #[cfg(target_arch = "wasm32")]
        {
            let result =
                self.agent
                    .runtime
                    .packet_command(agent_core::ResourceCommand::SubmitPacket {
                        owner: self.owner,
                        packet,
                    })?;
            Ok(ffi::RejectedPacket::from_submission(result)?)
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = packet;
            Err(super::super::browser_required())
        }
    }
}

#[uniffi::export]
impl PacketSubscription {
    pub fn request_refresh(&self) -> Result<(), WebAgentError> {
        #[cfg(target_arch = "wasm32")]
        {
            self.agent
                .runtime
                .packet_command(agent_core::ResourceCommand::RequestRefresh {
                    owner: self.owner,
                })?;
            Ok(())
        }
        #[cfg(not(target_arch = "wasm32"))]
        Err(super::super::browser_required())
    }
}
