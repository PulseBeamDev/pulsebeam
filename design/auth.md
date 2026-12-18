# Participant credentials

## Project trust

Applications MUST keep the API key opaque and server-side. Signing SDKs split
exactly three fields, `ProjectId.ApiKeyId.base64url(PKCS#8 DER)`, copying the
first two verbatim to `iss` and `kid`. Import the Ed25519 private key using
standard RFC 8410 support. Never expose secrets in errors or logs.

The verifier, not the SDK, validates identities. Canonical project and key IDs
use `p_0` and `kid_0` plus 26 uppercase Crockford digits encoding a big-endian
RFC-variant UUIDv7 with two zero low padding bits. The version marker also
parses as O or o. The trusted registry binds `projectId` to `keys` entries
with `keyId` and `publicKey` (Ed25519 SPKI DER). Both key encodings use
unpadded base64url. Rotate to a fresh key ID and retain old public keys
until outstanding tokens expire. Never trust key material supplied by a JWT.

## Authorization

Expiration is absolute unsigned 64-bit Unix seconds. Signers MUST NOT infer
a lifetime or check the clock. Each issuance, including renewal, uses a
fresh cryptographically random UUIDv4. Send only the token to the client.
Participant and selected room IDs match `[A-Za-z0-9_-]{1,36}`.

Grants are additive. Each requires nonempty `rooms` and `allow` arrays.
Actions are `join`, `publish`, `discover` and `subscribe`. Room patterns are exact
strings, `*`, or a prefix ending in `/*`; other wildcard positions are invalid.
Filters are exact participant ID, kind (`audio`, `video` or `data`) and label.
Omission means unrestricted; explicit null is invalid. Join cannot have filters,
and publish cannot filter by participant. An empty grant array authenticates a
principal but grants no access.

Each token permits at most 32 grants and 64 total room patterns, counted as
received, including duplicates. Each grant requires one to four distinct known
actions. Identifiers, labels and patterns are nonempty, control-free UTF-8 strings
of at most 256 bytes. No Unicode normalization or case folding is performed.
Unknown fields, malformed shapes, duplicate JSON members and incompatible filters
are rejected. The verifier parses only this fixed schema, not arbitrary JSON trees.

Admission requires an explicit room and a matching join grant.
The JWT never supplies a default room. Renewal and exact-resource cleanup first
bind the authenticated project and participant to the accepted resource. A valid
renewal can reduce grants, including removal of join, which terminates that resource.

## Wire representation

Signers MUST emit exactly these UTF-8 JSON fields, in this order, with no whitespace:

```text
{"alg":"EdDSA","kid":"<canonical key ID>","typ":"pb+jwt"}
{"iss":"<canonical project ID>","aud":"pb","sub":"<participant>","exp":<unsigned decimal digits>,"jti":"<canonical UUIDv4>","grants":[<grant objects>]}
```

Unpadded base64url encode each object, join with `.`, sign those literal ASCII
bytes using Ed25519 and the imported private key, then append `.` and the unpadded
base64url 64-byte signature. Grant fields serialize in `rooms`, `allow`,
`participant`, `kind`, `label` order, omitting absent filters. No `iat`, `nbf`,
`room`, `role`, or default JWT headers are emitted. The verifier rejects unknown
header and claim members; an optional empty `crit` header is accepted. The server matches the token project ID and key ID against the public key registry,
verifies the signature, and requires `now < exp`. The `jti` must be lowercase,
hyphenated UUID text with version 4 and RFC variant bits. The server records it
with the verified project and connection only after admission or renewal succeeds.
A token can be used on multiple connections. Its ID does not enforce uniqueness,
prevent replay, or change permissions.

Signers and verifiers MUST cap the complete encoded token at 8,192 bytes, including separators and signature. Reject oversized output before signing.
