import { useState } from "react";
import {
  Alert,
  Box,
  Button,
  Paper,
  Stack,
  TextField,
  Typography,
} from "@mui/material";
import { DeviceSettings } from "./DeviceSettings";
import { MediaPreview } from "./MediaPreview";
import { requestMedia, useMeetMedia } from "./MeetMediaProvider";
import { defaultServerUrl } from "@/lib/config";
import { normalizeEndpoint } from "@/lib/model";
import { Radio } from "lucide-react";

export function Lobby({
  onJoin,
}: {
  onJoin(token: string, endpoint: string, room: string): void;
}) {
  const [token, setToken] = useState("");
  const [room, setRoom] = useState("");
  const roomInvalid =
    new TextEncoder().encode(room).length > 256 || /\p{Cc}/u.test(room);
  const [serverURL, setServerURL] = useState(defaultServerUrl);
  const { capture, devices } = useMeetMedia();
  const { video, audio, status, error, request } = capture;
  const endpoint = normalizeEndpoint(serverURL);
  return (
    <Box
      component="main"
      className="meet-lobby grid min-h-dvh place-items-center p-3 sm:p-6"
    >
      <Paper
        elevation={3}
        className="w-full max-w-[560px] p-4 sm:p-6"
        sx={{ borderRadius: 3 }}
      >
        <Stack spacing={2.5}>
          <Box>
            <Stack
              direction="row"
              spacing={1}
              sx={{ alignItems: "center", color: "primary.main" }}
            >
              <Radio size={22} />
              <Typography variant="subtitle1" sx={{ fontWeight: 700 }}>
                PulseBeam Meet
              </Typography>
            </Stack>
            <Typography variant="h5" component="h1" sx={{ fontWeight: 700 }}>
              Ready to join?
            </Typography>
            <Typography variant="body2" color="text.secondary">
              Check your camera and microphone before entering.
            </Typography>
          </Box>
          <MediaPreview />
          {error && <Alert severity="error">{error.message}</Alert>}
          {devices.error && (
            <Alert severity="warning">{devices.error.message}</Alert>
          )}
          {(!video || !audio) && (
            <Button
              data-action="capture"
              disabled={status === "requesting"}
              onClick={() => void requestMedia(request)}
            >
              {status === "requesting"
                ? "Requesting camera and microphone…"
                : error
                  ? "Retry capture"
                  : "Enable camera and microphone"}
            </Button>
          )}
          <Stack direction={{ xs: "column", sm: "row" }} spacing={2}>
            <DeviceSettings />
          </Stack>
          <Stack
            component="form"
            spacing={2}
            onSubmit={(event) => {
              event.preventDefault();
              if (video && audio && endpoint && room && !roomInvalid)
                onJoin(token, endpoint, room);
            }}
          >
            <TextField
              label="Bearer token"
              type="password"
              fullWidth
              required
              value={token}
              onChange={(event) => setToken(event.target.value)}
              autoComplete="off"
            />
            <TextField
              label="Server URL"
              name="endpoint"
              fullWidth
              value={serverURL}
              slotProps={{ htmlInput: { inputMode: "url" } }}
              onChange={(event) => setServerURL(event.target.value)}
              error={!endpoint}
              helperText={
                !endpoint &&
                "Enter an absolute HTTP(S) URL without query or fragment."
              }
            />
            <TextField
              label="Room"
              name="room"
              fullWidth
              required
              value={room}
              error={roomInvalid}
              helperText={
                roomInvalid &&
                "Use at most 256 UTF-8 bytes and no control characters."
              }
              onChange={(event) => setRoom(event.target.value)}
              autoComplete="off"
            />
            <Button
              type="submit"
              size="large"
              variant="contained"
              fullWidth
              disabled={!video || !audio || !endpoint || !room || roomInvalid}
            >
              Join room
            </Button>
          </Stack>
        </Stack>
      </Paper>
    </Box>
  );
}
