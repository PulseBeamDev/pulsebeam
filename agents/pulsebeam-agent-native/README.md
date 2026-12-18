# PulseBeam Agent Native

Native Rust and generated foreign APIs for caller-fed media and PulseBeam session control. The shared actor executes `agent-core` effects through libwebrtc; applications own capture, device permissions and rendering.

## Install the generated archives

The packages are not published to npm or PyPI. Obtain the archives from a trusted build before installing them. Use a Linux x86_64 host with glibc 2.39 or newer.

With Node 22, install the npm archive in your application. npm resolves its pinned `@ubjs` dependencies from the registry:

```sh
npm install --ignore-scripts /path/to/node_package.tgz
node --input-type=module -e 'import { Agent } from "@pulsebeam/agent"; console.log(typeof Agent)'
```

With Python 3.12, install the wheel in your virtual environment:

```sh
python -m pip install /path/to/pulsebeam_agent-0.3.2-py3-none-manylinux_2_39_x86_64.whl
python -c 'from pulsebeam_agent import pulsebeam_agent_native as native; print(native.Agent)'
```

The commands print the generated Agent class, confirming that the package and native library load. They do not establish a session. Use an application-issued session endpoint and participant token to connect; applications must keep signing secrets on their backend. Import the Agent and shared types from `@pulsebeam/agent` in Node. Python uses `pulsebeam_agent.pulsebeam_agent_core` and `pulsebeam_agent.pulsebeam_agent_native`.

Construction does not join a room. Call `agent.join("conference-42")` with
a token granting access to that room. Check `agent.state()` for admission:
the call records intent, not media readiness. Close observation cursors,
await resource and Agent closure, and stop your own devices.

Only these local Linux builds are covered, not mobile runtimes, hardware
qualification or publication. See [source builds](https://github.com/PulseBeamDev/pulsebeam/blob/main/docs/build.md#native-sdk-archives).
