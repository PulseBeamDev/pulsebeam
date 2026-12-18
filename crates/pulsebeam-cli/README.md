# pulsebeam-cli

Operate and benchmark PulseBeam. Verify the checksum of the release archive
for your platform, extract it, then run `./pulsebeam-cli --help` inside it.

To create a project and its first key, run `./pulsebeam-cli key` in a private
terminal. It prints a private API key for your backend and public registry
JSON for the server. It does not write files. Never log the output or give
the API key to clients. Public development credentials are unsafe on exposed servers.

[Installation and platform support](https://github.com/PulseBeamDev/pulsebeam/blob/main/docs/releasing.md)
