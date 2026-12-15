use pulsebeam_udp::BoundUdpSocket;

use crate::control::steering::Steering;
pub struct SimSteering;

impl Steering for SimSteering {
    fn pin_flow_to_owner(
        &mut self,
        source: std::net::SocketAddr,
        destination: std::net::SocketAddr,
        socket: u16,
    ) {
        pulsebeam_runtime::net::install_steering_flow(source, destination, socket);
    }
}

pub fn attach(_sockets: &[BoundUdpSocket]) -> anyhow::Result<Box<dyn Steering>> {
    Ok(Box::new(SimSteering {}))
}
