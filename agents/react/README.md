# PulseBeam React

Install matching browser SDK archives from a trusted build in your React app.
Use a matching server; compatibility across releases is not guaranteed.

```sh
npm install /path/to/web-package.tgz /path/to/react-package.tgz
```

Supply a short-lived participant token from your backend with Join permission
for this room. Never send signing keys to the browser.

```tsx
import { useAgent } from "@pulsebeam/react";

export function Join({ endpoint, token }: { endpoint: string; token: string }) {
  const agent = useAgent({ endpoint, token });
  return <button onClick={() => agent.join("conference-42")}>Join</button>;
}
```

The click requests admission. Check `agent.state()` for the result. React
closes the Agent on unmount. Remount for a new endpoint or participant,
not a token refresh. Capture has a separate lifetime.

[Set up a room with audio and video](https://github.com/PulseBeamDev/pulsebeam/blob/main/docs/react/quickstart.md)
