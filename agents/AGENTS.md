# Agent SDK boundaries

- Keep [client policy and session lifetimes](../design/client.md) consistent across hosts. Use Core's shared types rather than platform copies to work around binding friction.
- Change binding definitions or generators at their source, then regenerate with the owning package.
