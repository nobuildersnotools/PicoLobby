use minecraft_protocol::prelude::*;

#[derive(PacketIn)]
pub struct SetPlayerRotationPacket {
    pub yaw: f32,
    pub pitch: f32,
    #[protocol_version(min = V1_21_4)]
    pub v1_21_4_flags: u8,
    #[protocol_version(max = V1_21_2)]
    pub on_ground: bool,
}
