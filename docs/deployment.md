---
title: Deployment
description: Run a matching PulseBeam server and SDK behind TLS, with private health and metrics.
---

# Deploy PulseBeam

Start with one server using production authentication. Verify that two users can
exchange media before adding regional routes. Use a server image and SDK archives
built from the same revision. Do not substitute an older server image or assume
that registry `latest` is compatible with the current SDK.

## Run the server with production credentials

You need a Linux amd64 host with an address that clients can reach for ICE, Docker
with host networking, a DNS name for HTTPS signaling, a current IANA
`leap-seconds.list` from your host's time zone data package, and a matching server image.
Only pass `--unsmeared-utc` when the host time service actually uses unsmeared UTC.
If you are producing the image yourself, see [Runtime image](/releasing#runtime-image).

1. Generate a project API key and its public registry. The matching source CLI
   provides `./bazel run //:cli -- key`. Run it in a private terminal: its output
   includes the private API key. Store that key only in your application backend's
   secret store. Save only the public registry JSON as `key-registry.json`.
2. Set `PULSEBEAM_SERVER_IMAGE` to the matching image, preferably pinned by digest.
   On the server host, start PulseBeam without `--dev`:

   ```sh
   docker run --rm --name pulsebeam --network host \
     --mount "type=bind,src=$PWD/key-registry.json,dst=/app/key-registry.json,readonly" \
     --mount type=bind,src=/usr/share/zoneinfo/leap-seconds.list,dst=/app/leap-seconds.list,readonly \
     "$PULSEBEAM_SERVER_IMAGE" \
     --utc-policy /app/leap-seconds.list --http-listen 127.0.0.1:7070 --rtc-port 3478
   ```

   The image runs as UID/GID 65532. That user must be able to read both mounted
   files. If your time zone package installs the UTC policy at a different path,
   use that path as the mount source. The non-default RTC port avoids needing permission to bind port 443
   and leaves TCP 443 available for HTTPS. It does not enable development auth.
3. Put your TLS reverse proxy on the same host. For example, with DNS and HTTPS
   certificates managed by Caddy:

   ```caddyfile
   media.example.com {
       reverse_proxy 127.0.0.1:7070
   }
   ```

   Replace `media.example.com` with your DNS name. Proxy signaling only.
   WebRTC and Native use UDP 3478 directly. WebRTC also supports passive
   ICE-TCP on TCP 3478.
   Clients must be able to reach the advertised addresses and port. Use `--iface`
   to select an interface on a multihomed host. Do not assume a proxy, NAT, or
   port mapping rewrites the advertisement.

4. Check liveness on the host with `curl -fsS http://127.0.0.1:6060/healthz`.
   Then use the [React quickstart](/react/quickstart) with the matching SDK archives
   and `https://media.example.com` as the endpoint. Your application backend must
   authorize the user before signing a short-lived token. Grant `join` and
   `publish` only to publishers, and grant `subscribe` and, when needed, `discover`
   only for the rooms that viewer can access. Send the browser the token, never
   the signing key. Verify that a subscriber decodes the publisher's video. A
   successful `/healthz` alone does not verify signaling or media.

| Listener in this example | Access |
| --- | --- |
| TCP 443, HTTPS proxy | Clients |
| UDP 3478, WebRTC and Native; TCP 3478, passive ICE-TCP | Clients |
| TCP 7070, cleartext signaling | Loopback only |
| TCP 6060, health, metrics and profiling | Loopback only |

Do not proxy the internal listener. A private collector on another host needs an
explicit `--internal-listen` address and firewall rules that restrict it to the
collector. The internal routes do not authenticate callers.

## Route session requests to the same edge

Use matching SDKs and server images. Web and Native create sessions at
`/api/v1/native/webrtc`. Native clients use `/api/v1/native/rtp`. Keep
`PATCH` and `DELETE` requests to the returned `Location` on the same HTTPS
origin and route them to the edge that created the session.

Native clients pin the edge's DTLS fingerprint from the authenticated HTTPS
response. Use a trusted certificate at the proxy and make sure the advertised
UDP address is reachable from the client.

## Qualify a regional topology before using it

Fabric v0 is experimental. Use the same server version on every node and
rehearse on a private network before relying on it. There is no fallback to
older regional protocols. Gossip is neither authenticated nor encrypted.
Restrict it to trusted hosts even when the media network is private.

### Prepare identities and paths

1. Give each member a separate writable `--data-dir`. Allocate its node ID
   by starting once with `cluster.topology = "single_node"`, no peers, and
   matching loopback gossip listen and advertise addresses. Record the node
   ID from the membership startup log and stop the server. Never copy or roll
   back this directory.
2. Set `cluster.topology = "multi_node"`. Distribute the same
   `[cluster.deployment.fabric.roster]` to all members. List the exact
   `namespaces` (`project-id/room-id`) allowed to cross the network. Set
   `interests` and `declarations` for the workload, including idle discovery.
   Use `gateways = []` for one region.
3. In each `[[cluster.deployment.fabric.roster.routers]]` entry, assign
   `id` as a quoted nonzero decimal 64-bit number. Set `member` to the node
   ID, `region` to a positive integer and `edge` to true only for application
   endpoints. Give each router its own certificate, with `name` matching its
   DNS identity and `certificate_der` containing unpadded URL-safe base64
   of the leaf DER. For each local router, add a
   `[[cluster.deployment.fabric.credentials]]` entry with `router` and paths
   `certificate_pem`, `private_key_pem` and `peer_ca_pem`. Allow both client
   and server authentication.
4. Under each `[[cluster.deployment.fabric.roster.links]]`, define two
   `[[cluster.deployment.fabric.roster.links.ends]]` entries with `router`,
   `tcp` (IP and port), `udp_port` on that IP, `cost`, `qualified_payload`,
   `egress` and `qualified_bps`. Restrict these ports to the configured
   neighbors. The lower router ID initiates TLS. Test the roster's common
   `ceiling` (512 to 1,232 protected UDP payload bytes) in both directions.
5. Set roster `normal_bps`, `failover_bps` and `repair`. Size each link's
   `session_bps` for media, reports and repairs. Use the same `egress` ID
   for directions sharing a bottleneck on one member. Include paused and
   repair sources in `active_ssrcs`, and replacements in `epoch_ssrcs`.
   Set `setup_ms`, `feedback_ms` and `feedback_age_ms`. If startup rejects
   the feedback budget, reduce the admitted workload or increase verified
   capacity. Increasing a configured rate does not provision bandwidth.

### Enroll application edges

A transit-only member sets `cluster.deployment.transit_member` to its node
ID. Omit ownership and enrollment on that member. Do not direct client
requests to it.

For restartable edges, set `cluster.deployment.boot_admission = true`.
Under `[cluster.deployment.ownership]`, configure `local_node`,
`local_generation`, a common nonzero 32-hex-digit `authority_epoch` and a
private `receipt_key_file`. Add a `[[cluster.deployment.ownership.peers]]`
entry for each other edge with its `node`, `generation` and public
`receipt_key`. These generations are enrollment minimums. Use distinct
IPv6 TCP addresses for `listen` and `endpoint` under each peer's `tls`
table. Supply `peer_name` and file paths for `certificate_pem`,
`private_key_pem`, `peer_ca_pem` and `peer_certificate_der`. Keep private
keys separate from tenant signing keys.

With each edge offline, enroll once:

```sh
pulsebeam --config /app/region.toml --data-dir /app/state --enroll-regional-boots
```

Start normally with the same configuration and state directory, omitting
`--enroll-regional-boots`. Never delete the generation floors to force a
restart. Missing or corrupt state requires reprovisioning. Coordinate changes
to certificate pins and receipt keys across peers.

## Check protection and recover service

- Check `/healthz` and scrape `pulsebeam_fabric_sessions_live` from
  `/metrics` on the internal listener. After startup, compare the count with
  the expected local neighbor sessions. This measures authenticated sessions,
  not ownership admission, UDP reachability or viewer quality. A rise in
  `pulsebeam_fabric_sessions_closed_total` counts session exits, including
  planned replacements. Check the node logs for the cause.
- Compare changes in `pulsebeam_fabric_primary_packets_total` and
  `pulsebeam_fabric_udp_bytes_total`. The first counts submitted primary
  packets. The second includes protected feedback and repairs but excludes
  IP and UDP headers. Idle sessions still send reports.
- Check `pulsebeam_fabric_feedback_age_seconds` for elapsed time from a
  transmission to its correlated feedback. Missing feedback gives no sample.
  `pulsebeam_fabric_pacing_delay_seconds` covers only deferred primaries that
  reached protection. Neither measurement is a client playout delay.
- Pin a publisher and viewers to different edges. Verify discovery while
  idle, decode after subscribing, and continued discovery after the last
  viewer releases. Keep each client's requests on its issuing edge.
- Test loss of a relay and of UDP alone. Check decode on the affected
  branch and an independent viewer. Fabric selects one supply at a time,
  so a replacement can interrupt playback. A lost transit path should not
  revoke independent ownership. Verify bidirectional payload capacity before
  returning a failed path to service. Do not infer recovery from TLS alone.
- During API key rotation, deploy a registry with both public keys before signing
  new tokens with the replacement. Remove the old key only after the overlap
  window. The registry is loaded at startup. For clustered registry updates,
  restart one node at a time and verify renewed peer admission and media before
  advancing. Do not roll back the durable node identity or peer floors. Use only
  image and configuration rollbacks that support the same state format.
- Keep incident captures access restricted. Correlate using scoped support
  references instead of capturing tokens, SDP, or media in metrics or alert
  labels. A healthy process with no decoded media calls for an end-to-end
  signaling, ICE and subscription check, not only a restart.
