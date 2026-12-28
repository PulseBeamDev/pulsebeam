//! Fabric Appendix E: the source encoders run independently of viewer demand.
use pulsebeam_agent_core::media::units::{Access, Codec, Depacketizer, Event, OrderedPacket};
use pulsebeam_core::{
    fabric::{
        canonical::{Budget, Priority},
        media_source::Limits,
    },
    media::{
        self, PacketBudget,
        independent::{
            self, Codec as Binding, Committed,
            assembly::{Assembly, DropReason},
            ingress::{Ingress, Received, Transmission},
            output::{ClientPacket, Output},
        },
    },
    rtp_window::Usage,
};
use pulsebeam_rtc_simulation::{SimulationWorld, StockPicture, stock_periodic};
use pulsebeam_webrtc_sys::{
    OwnedVideoDecoder, SessionRuntime, VideoCodecFormat, VideoDecoderFactoryHandle, VideoFrame,
};
use std::time::{Duration, Instant};

const RANKS: [(u16, u16, u32); 3] = [(320, 180, 20), (640, 360, 23), (1280, 720, 17)];
const CAPACITY: Usage = Usage {
    packets: 512,
    bytes: 256 * 1024,
};
const LIFETIME: Duration = Duration::from_millis(120);
const SWITCH: Duration = Duration::from_secs(1);

fn decode(decoder: &mut OwnedVideoDecoder, data: &[u8], timestamp: u32, key: bool) -> VideoFrame {
    let (frame, status) = decoder.decode(data, timestamp, key).unwrap();
    assert!(status >= 0);
    assert_eq!(frame.rtp_timestamp, timestamp);
    frame
}

fn packetize(codec: Codec, au: &StockPicture, first: u32) -> Vec<media::Packet<Vec<u8>>> {
    let budget = PacketBudget::new(1050).unwrap();
    let ts = au.timestamp;
    match codec {
        Codec::H264 => media::H264::new(budget)
            .unwrap()
            .packetize(first, ts, au.data.clone())
            .unwrap()
            .collect(),
        Codec::Vp8 => media::vp8::packetize(budget, first, ts, &[&au.data])
            .unwrap()
            .collect(),
        Codec::Vp9 => {
            use media::vp9::{Descriptor, References};
            let descriptor = Descriptor {
                picture_id: None,
                predicted: !au.keyframe,
                layer: None,
                references: References::Structured {
                    tl0_picture_index: None,
                },
                frame_start: true,
                frame_end: true,
                scalability: None,
                not_reference_for_upper_spatial: false,
            };
            media::vp9::packetize(budget, first, ts, true, &descriptor, &au.data)
                .unwrap()
                .collect()
        }
        Codec::Av1 => media::av1::packetize(budget, first, ts, au.keyframe, true, &au.data)
            .unwrap()
            .collect(),
        Codec::Opus => unreachable!(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AtSeventeen {
    Complete,
    Lost,
    Late,
}

struct Sample {
    original: StockPicture,
    decoded: VideoFrame,
    unit: Committed,
}

struct Viewer {
    fault: AtSeventeen,
    assembly: Assembly,
    output: Output,
    client: Depacketizer<()>,
    sequence: u64,
    decoder: OwnedVideoDecoder,
    vp8_reference: Option<OwnedVideoDecoder>,
}

impl Viewer {
    fn receive(&mut self, index: u32, now: Instant, pictures: &[Sample; 3]) {
        self.output.expire_assembly(now, &mut self.assembly);
        assert_eq!(self.output.expire(now), None);
        let desired = match index {
            0 => Some(0),
            12 | 95 => Some(2),
            51 => Some(1),
            72 => Some(0),
            _ => None,
        };
        if let Some(slot) = desired {
            let old = self.output.demand();
            self.output
                .request(now, Some(slot), true, now + SWITCH)
                .unwrap();
            assert_eq!(self.output.demand(), old | (1 << slot));
        }
        let mut late = None;
        for Sample { unit, .. } in pictures {
            let packets = unit.packets();
            let damaged =
                index == 17 && unit.picture().slot == 2 && self.fault != AtSeventeen::Complete;
            for (i, packet) in packets.iter().enumerate() {
                let original = packet.original().unwrap();
                if original.dd.select(self.output.demand()).unwrap().priority == Priority::Prune {
                    continue;
                }
                if damaged && i == packets.len() / 2 {
                    if self.fault == AtSeventeen::Late {
                        late = Some(packet);
                    }
                    continue;
                }
                let complete = self.assembly.push(now, packet, now + LIFETIME).unwrap();
                assert_eq!(complete.is_some(), !damaged && original.marker);
                if let Some(candidate) = complete {
                    self.output.push(now, candidate).unwrap();
                }
            }
        }
        // Evaluate all candidates before committing, including the incumbent at equal time.
        let mut packets = Vec::new();
        let sent = self
            .output
            .prepare(now, CAPACITY.packets, |_| PacketBudget::new(900))
            .unwrap_or_else(|| panic!("{:?} stalled at {index}", self.fault))
            .commit(now, |_, batch| {
                packets = batch;
                true
            })
            .unwrap();
        let expected = match index {
            0..17 => 0,
            17..34 if self.fault != AtSeventeen::Complete => 0,
            17..69 => 2,
            69..80 => 1,
            80..102 => 0,
            _ => 2,
        };
        let input = &pictures[expected];
        assert_eq!(
            sent.picture,
            input.unit.picture(),
            "{:?} sample {index}",
            self.fault
        );
        assert_eq!(sent.sample, i64::from(input.original.timestamp));
        assert_eq!(sent.first, input.unit.first());
        self.check_pixels(packets, now, input);
        let mut after = now;
        if let Some(packet) = late {
            after += Duration::from_millis(1);
            let repaired = self
                .assembly
                .push(after, packet, now + LIFETIME)
                .unwrap()
                .unwrap();
            assert_eq!(self.output.push(after, repaired), Err(DropReason::Invalid));
        }
        assert!(
            self.output
                .prepare(after, CAPACITY.packets, |_| PacketBudget::new(900))
                .is_none()
        );
    }

    fn check_pixels(&mut self, packets: Vec<ClientPacket>, now: Instant, input: &Sample) {
        let timestamp = input.original.timestamp;
        let keyframe = input.original.keyframe;
        let mut event = None;
        for packet in packets {
            assert!(event.is_none());
            event = self
                .client
                .push(
                    (),
                    OrderedPacket {
                        sequence: self.sequence,
                        timestamp,
                        rtp_time: None,
                        arrived_at: now,
                        marker: packet.marker,
                        payload: &packet.payload,
                        descriptor: packet.descriptor.as_deref(),
                    },
                )
                .unwrap();
            self.sequence += 1;
        }
        let Some(Event::Unit(unit)) = event else {
            panic!("no complete client picture")
        };
        // Stock VP8 postprocessing uses previously displayed pictures, even
        // on a keyframe. Decode the prescribed splice independently from
        // encoder bytes, not from the packetizer or the observed selection.
        let selected;
        let reference = if let Some(decoder) = &mut self.vp8_reference {
            assert!(unit.data == input.original.data);
            selected = decode(decoder, &input.original.data, timestamp, keyframe);
            assert_eq!(
                (selected.width, selected.height),
                (input.decoded.width, input.decoded.height)
            );
            &selected
        } else {
            &input.decoded
        };
        assert_eq!(unit.access == Access::IndependentVideo, keyframe);
        let frame = decode(&mut self.decoder, &unit.data, timestamp, keyframe);
        assert_eq!(
            (frame.width, frame.height),
            (reference.width, reference.height)
        );
        assert!(
            frame.buffer.as_bytes() == reference.buffer.as_bytes(),
            "{:?} changed pixels at {}",
            self.fault,
            reference.rtp_timestamp
        );
    }
}

fn staggered(name: &str, codec: Codec, binding: Binding) {
    let world = SimulationWorld::acquire();
    let runtime = world.controlled.runtime().unwrap();
    let env = runtime.create_environment().unwrap();
    let factory = VideoDecoderFactoryHandle::builtin().unwrap();
    let format = if codec == Codec::H264 {
        VideoCodecFormat::new(name)
            .with_parameter("packetization-mode", "1")
            .with_parameter("profile-level-id", "42e01f")
    } else {
        VideoCodecFormat::new(name)
    };
    let decoder = || factory.create_decoder(&env, &format).unwrap();
    let mut sources = RANKS.map(|(width, height, period)| {
        let pictures = stock_periodic(&world, &format, width, height, period).unwrap();
        assert_eq!(pictures.len(), 120, "{name} {width}x{height}");
        pictures.into_iter()
    });
    let mut reference = RANKS.map(|_| decoder());
    let mut sequences = [65000, 65500, 65534];
    let mut publisher = Ingress::new(
        binding,
        Budget::new(512).unwrap(),
        &sequences.map(|n| Some(u64::from(n))),
        Limits {
            positions: 4096.try_into().unwrap(),
            max_age: LIFETIME,
            max_idle: SWITCH,
        },
        CAPACITY,
        LIFETIME,
    )
    .unwrap();
    let mut viewers =
        [AtSeventeen::Complete, AtSeventeen::Lost, AtSeventeen::Late].map(|fault| Viewer {
            fault,
            assembly: Assembly::new(binding, [CAPACITY; 3]),
            output: Output::new(binding, 8, CAPACITY, SWITCH, Some(u16::MAX)).unwrap(),
            client: Depacketizer::new((), codec),
            sequence: 65534,
            decoder: decoder(),
            vp8_reference: (codec == Codec::Vp8).then(decoder),
        });
    let start = Instant::now();
    world.bind_clock(start);
    for index in 0..120u32 {
        let timestamp = index * 3000;
        let now = start + Duration::from_nanos(u64::from(index) * 1_000_000_000 / 30);
        world.advance_clock_to(now);
        let pictures = std::array::from_fn(|slot| {
            let (width, height, period) = RANKS[slot];
            let au = sources[slot].next().unwrap();
            assert_eq!(au.timestamp, timestamp);
            assert_eq!(
                au.keyframe,
                index.is_multiple_of(period),
                "{name} slot {slot} at {index}"
            );
            let frame = decode(&mut reference[slot], &au.data, timestamp, au.keyframe);
            assert_eq!(
                (frame.width, frame.height),
                (u32::from(width), u32::from(height))
            );
            if index == 0 && slot != 0 {
                publisher.common_origin(slot as u8).unwrap();
            }
            for packet in packetize(codec, &au, sequences[slot]) {
                publisher
                    .admit(
                        slot as u8,
                        now,
                        Received {
                            transmission: Transmission::Primary(u64::from(packet.sequence)),
                            timestamp: packet.timestamp,
                            marker: packet.marker,
                            payload: &packet.payload,
                            arrival: now,
                            expires: now + LIFETIME,
                        },
                    )
                    .unwrap();
                sequences[slot] += 1;
            }
            let unit = publisher
                .poll(slot as u8, now)
                .unwrap_or_else(|e| panic!("{name} slot {slot} at {index}: {e:?}"))
                .unwrap();
            assert_eq!(unit.picture().slot as usize, slot);
            assert_eq!(
                unit.picture().distance,
                (!index.is_multiple_of(period)).then_some(3)
            );
            if index == 17 && slot == 2 {
                assert!(unit.packets().len() >= 3);
            }
            Sample {
                original: au,
                decoded: frame,
                unit,
            }
        });
        for viewer in &mut viewers {
            viewer.receive(index, now, &pictures);
        }
    }
    for decoder in reference {
        assert_eq!(decoder.release(), 0);
    }
    for viewer in viewers {
        assert_eq!(viewer.decoder.release(), 0);
        if let Some(decoder) = viewer.vp8_reference {
            assert_eq!(decoder.release(), 0);
        }
    }
}

#[test]
fn h264() {
    staggered(
        "H264",
        Codec::H264,
        Binding::H264(independent::h264::Limits::negotiated(Some(0x42e01f), 1280, 720).unwrap()),
    );
}
#[test]
fn vp8() {
    staggered(
        "VP8",
        Codec::Vp8,
        Binding::Vp8 {
            width: 1280,
            height: 720,
        },
    );
}
#[test]
fn vp9() {
    staggered(
        "VP9",
        Codec::Vp9,
        Binding::Vp9 {
            width: 1280,
            height: 720,
        },
    );
}
#[test]
fn av1() {
    staggered(
        "AV1",
        Codec::Av1,
        Binding::Av1(independent::av1::Limits {
            level: 5,
            width: 1280,
            height: 720,
            high_tier: false,
            ten_bit: false,
            monochrome: false,
        }),
    );
}
