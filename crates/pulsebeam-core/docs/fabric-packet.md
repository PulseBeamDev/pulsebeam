# FabricPacket reference

A `FabricPacket` is an in-memory image, not a wire format. It holds a profile,
marker, low 32 bits of the source position, sampling timestamp, ordered extension
values and opaque payload bytes. The publication owns the extended position.
The installed output owns the projected sequence, SSRC and payload type.

## Link RTP

Use the installed `wan::Window` to write or read a primary. Link sends RTP v2
with a 12-byte base header, no CSRCs or RTP padding, and an optional RFC 8285
extension block. The window selects one aligned range of 32,768 positions.
Only one position in that range can match the 16-bit RTP sequence. Reject
a sequence outside the range, a different SSRC or a mismatched payload type.

The table lists primary payload types on Link, not endpoint assignments.
When RTX is installed, its payload type is the primary value plus eight.
The associated RTX SSRC has its own sequence space. Its payload starts with
the original two-byte sequence number. Reserve that space when admitting
a repairable primary. A 1,232-byte path with a 16-byte GCM tag leaves at
most 1,216 bytes for the complete plaintext RTP packet.


| Primary PT | Payload | Clock |
| --- | --- | --- |
| 96 | Opus RTP payload | 48 kHz |
| 97 | H.264 RTP payload | 90 kHz |
| 98 | AV1 RTP payload | 90 kHz |
| 99 | Peer Data | 90 kHz |
| 100 | VP8 RTP payload | 90 kHz |
| 101 | VP9 RTP payload | 90 kHz |
| 102 | Opaque application bytes | 48 or 90 kHz, as installed |

The marker is profile-specific. Topic endpoints interpret it as the end of a message. Fabric does not decode message fragments or exchange application receipts.

## Extension registry

The window's emission mask uses bit *n* for ID *n*. Check each element against
the mask and the profile. IDs must increase strictly. A one-byte element header
encodes the ID and the length minus one in four bits each. A two-byte header
uses one byte each for ID and length. The form must be enabled on the window.
Use only enough zero padding to align the block to a four-byte boundary.

| ID | Minimum revision | Profiles | Value |
| --- | --- | --- | --- |
| 2 | 0 | All | Dependency Descriptor, 3 to 255 bytes for media and 3 to 96 for DATA |
| 3 | 0 | All | Absolute Capture Time, 8 or 16 bytes |
| 4 | 1 | Opus | RFC 6464 audio level, 1 byte |
| 5 | 1 | Video | Video orientation, low four bits of one byte |
| 6 | 1 | Video | Video Layers Allocation, validated VLA value |
| 7 | 1 | Video | Video content type, one byte (0 or 1) |
| 8 | 1 | Video | Color space, 4 or 28 bytes |
| 9 | 1 | Video | Playout delay, two packed 12-bit values (minimum ≤ maximum), 3 bytes |

## Forwarding evidence

Extension support alone does not prove a packet is safe to discard. For a
descriptor-required encoding, validate Dependency Descriptors against the
source context and require them on every non-padding primary. Absolute Capture
Time is timing evidence, not an expiry deadline.

Video payloads keep their negotiated packetization: H.264 single NAL, STAP-A, or FU-A; VP8 and VP9 RTP payload descriptors; or AV1 RTP aggregation headers with OBU elements. Later spatial frames can share the same timestamp as the first. The marker terminates the transmitted picture; DD first and last flags delimit individual frames. A filtered projection preserves required ancestors and rewrites DD in the destination frame-number space rather than attaching a second descriptor.
