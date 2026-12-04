import { useCallback, useEffect, useMemo, useState } from "react";
import {
  AgentError,
  AgentStatus,
  ErrorCode,
  LogLevel,
  Data,
  usePublish,
  useSubscribe,
  useWatch,
  WatchStatus,
  useAgent,
  useCapture,
  type PlaybackError,
  type VideoCollectionEntry,
} from "@pulsebeam/react";
import {
  Alert,
  Box,
  Button,
  Chip,
  IconButton,
  Menu,
  MenuItem,
  Paper,
  Popover,
  Stack,
  TextField,
  Typography,
} from "@mui/material";
import * as Icons from "lucide-react";
import { DeviceSettings } from "./DeviceSettings";
import { requestMedia, useMeetMedia } from "./MeetMediaProvider";
import { RoomAudio, RoomVideo, type PlaybackNotice } from "./RoomPlayback";
import { useChat } from "@/hooks/chat";
import { reactionEmojis, useReaction } from "@/hooks/reaction";
import { useVideoLayout } from "@/hooks/video-layout";

const CONNECTION_LABEL: Record<AgentStatus, string> = {
  [AgentStatus.Idle]: "idle",
  [AgentStatus.Joining]: "joining",
  [AgentStatus.Joined]: "connected",
  [AgentStatus.Recovering]: "recovering",
  [AgentStatus.Failed]: "failed",
  [AgentStatus.Closed]: "closed",
};

export function Room({
  token,
  endpoint,
  room,
  onLeave,
}: {
  token: string;
  endpoint: string;
  room: string;
  onLeave(): void;
}) {
  const agent = useAgent({ endpoint, token, logLevel: LogLevel.Debug });
  const displayCapture = useCapture("display", {
    video: { width: 1920, height: 1080, frameRate: 30 },
    audio: false,
  });
  const { capture, devices, cameraOn, micOn, setCameraOn, setMicOn } =
    useMeetMedia();
  const {
    video: screen,
    stop: stopShare,
    request: requestShare,
  } = displayCapture;
  const agentState = agent.state();
  const { room: admittedRoom, participantId } = agentState;
  const connected = agentState.status === AgentStatus.Joined;
  const Camera = agent.video("camera");
  const Microphone = agent.audio("microphone");
  const Screen = agent.video("screen");
  const [deviceAnchor, setDeviceAnchor] = useState<HTMLElement | null>(null);
  const [reactionAnchor, setReactionAnchor] = useState<HTMLElement | null>(
    null,
  );
  const [draft, setDraft] = useState("");
  const [sending, setSending] = useState(false);
  const [chatOpen, setChatOpen] = useState(false);
  const [playbackErrors, setPlaybackErrors] = useState<
    ReadonlyMap<string, PlaybackError>
  >(() => new Map());
  const playbackError = useCallback<PlaybackNotice>((view, failure) => {
    setPlaybackErrors((before) => {
      if (!failure && !before.has(view)) return before;
      const next = new Map(before);
      if (failure) next.set(view, failure);
      else next.delete(view);
      return next;
    });
  }, []);
  const [catalogScope, setCatalogScope] = useState<{
    room: string;
    cursor: Uint8Array;
  }>({
    room,
    cursor: new Uint8Array(),
  });
  const pinnedRoom = agent.room(room);
  const cursor = catalogScope.room === room ? catalogScope.cursor : undefined;
  const watch = useWatch(pinnedRoom, { limit: 100, cursor });
  const catalogState = watch?.state();
  const page =
    catalogState?.status === WatchStatus.Live ? catalogState : undefined;
  const participants = useMemo(() => page?.participants ?? [], [page]);
  const firstPage = () => {
    setCatalogScope({ room, cursor: new Uint8Array() });
  };
  usePublish(Camera, capture.video, { enabled: cameraOn });
  usePublish(Microphone, capture.audio, { enabled: micOn });
  usePublish(Screen, screen);
  const {
    messages,
    error: chatError,
    clearError: clearChatError,
    onEvent: receiveChat,
    onError: onChatError,
    send: sendChat,
  } = useChat(agent);
  const {
    reactions,
    sendError: reactionSendError,
    onEvent: receiveReaction,
    dismiss: dismissReaction,
    send: sendReaction,
  } = useReaction(agent);
  const videoSubscription = useSubscribe(pinnedRoom.video());
  const audioSubscription = useSubscribe(pinnedRoom.audio());
  const remoteVideoTracks = videoSubscription
    ?.state()
    .tracks.filter((entry) => entry.participantId !== participantId);
  const remoteAudioTracks = audioSubscription
    ?.state()
    .tracks.filter((entry) => entry.participantId !== participantId);
  const { remoteTracks, spotlight, setPin } = useVideoLayout(remoteVideoTracks);
  const connect = useCallback(() => agent.join(room), [agent, room]);
  useEffect(connect, [connect]);
  const recoverPlayback = async (view: string, failure: PlaybackError) => {
    try {
      await failure.retry();
    } catch (error) {
      if (!AgentError.Operation.instanceOf(error)) {
        reportError(error);
        return;
      }
      const { code } = error.inner.info;
      if (code !== ErrorCode.Cancelled && code !== ErrorCode.Superseded) return;
    }
    setPlaybackErrors((before) => {
      if (before.get(view) !== failure) return before;
      const next = new Map(before);
      next.delete(view);
      return next;
    });
  };
  const send = async () => {
    if (sending || !draft.trim()) return;
    const text = draft;
    setSending(true);
    try {
      if (await sendChat(text))
        setDraft((current) => (current === text ? "" : current));
    } finally {
      setSending(false);
    }
  };
  const selectReaction = (emoji: string) => {
    void sendReaction(emoji);
    setReactionAnchor(null);
  };
  const video = (
    entry: VideoCollectionEntry | null,
    fill: "contain" | "cover",
  ) => (
    <RoomVideo
      key={entry?.publicationId ?? "local"}
      view={`${fill}:${entry?.publicationId ?? "local"}`}
      notify={playbackError}
      source={entry ? entry.track : cameraOn ? capture.video : null}
      autoPlay
      mirror={!entry}
      className={
        fill === "cover"
          ? "h-full w-full object-cover"
          : "h-full w-full object-contain"
      }
    />
  );
  const tile = (entry: VideoCollectionEntry | null) => (
    <Box
      component="button"
      key={entry?.publicationId ?? "local"}
      aria-label={`Spotlight ${entry?.participantId ?? "your camera"}`}
      onClick={() => setPin(entry?.publicationId ?? "local")}
      className="relative aspect-video w-36 shrink-0 cursor-pointer overflow-hidden rounded-lg border-2 border-transparent bg-slate-900 p-0 hover:border-blue-500 focus-visible:border-blue-500 lg:w-full"
    >
      {video(entry, "cover")}
      <Typography
        variant="caption"
        className="absolute bottom-1 left-1.5 max-w-[90%] truncate rounded bg-slate-950/80 px-1.5 text-white!"
      >
        {entry?.participantId ?? "You"}
      </Typography>
    </Box>
  );
  return (
    <Box className="flex h-dvh min-w-0 flex-col bg-slate-50">
      {remoteAudioTracks?.map((entry) => (
        <RoomAudio
          key={entry.publicationId}
          view={`audio:${entry.publicationId}`}
          notify={playbackError}
          source={entry.track}
          autoPlay
        />
      ))}
      <Data
        track={pinnedRoom.data({ trackId: "chat" })}
        onEvent={receiveChat}
        onError={onChatError}
      />
      <Data
        track={pinnedRoom.data({ trackId: "reactions" })}
        onEvent={receiveReaction}
      />
      <Paper
        component="header"
        square
        elevation={0}
        className="flex shrink-0 items-center justify-between gap-2 border-b border-slate-200 px-2 py-2 sm:px-4 max-sm:[&_.MuiIconButton-root]:p-[5px]!"
      >
        <Stack
          direction="row"
          spacing={1}
          sx={{ minWidth: 0, alignItems: "center" }}
        >
          <Chip
            size="small"
            color={connected ? "success" : "warning"}
            label={participantId ?? "Joining…"}
            className="max-w-24 sm:max-w-65"
          />
          <Typography
            variant="caption"
            color="text.secondary"
            sx={{ display: { xs: "none", sm: "block" } }}
          >
            {admittedRoom ? `Room ${admittedRoom} · ` : ""}
            {CONNECTION_LABEL[agentState.status]}
          </Typography>
        </Stack>
        <Stack
          direction="row"
          spacing={0.25}
          sx={{ flexShrink: 0, alignItems: "center" }}
        >
          <IconButton
            aria-label={screen ? "Stop sharing" : "Share screen"}
            disabled={displayCapture.status === "requesting"}
            onClick={() =>
              screen ? stopShare() : void requestMedia(requestShare)
            }
          >
            {screen ? (
              <Icons.MonitorOff size={20} />
            ) : (
              <Icons.Monitor size={20} />
            )}
          </IconButton>
          <IconButton
            aria-label="Chat"
            aria-pressed={chatOpen}
            color={chatOpen ? "primary" : "default"}
            onClick={() => setChatOpen(!chatOpen)}
          >
            <Icons.MessageCircle size={20} />
          </IconButton>
          <IconButton
            aria-label="Devices and latency"
            onClick={(event) => setDeviceAnchor(event.currentTarget)}
          >
            <Icons.Settings2 size={20} />
          </IconButton>
          <IconButton aria-label="Retry connection" onClick={connect}>
            <Icons.RotateCcw size={20} />
          </IconButton>
          <Button
            color="error"
            variant="contained"
            onClick={onLeave}
            startIcon={<Icons.PhoneOff size={17} />}
            sx={{ minWidth: 72 }}
          >
            Leave
          </Button>
        </Stack>
      </Paper>
      <Popover
        open={Boolean(deviceAnchor)}
        anchorEl={deviceAnchor}
        onClose={() => setDeviceAnchor(null)}
        anchorOrigin={{ vertical: "bottom", horizontal: "right" }}
        transformOrigin={{ vertical: "top", horizontal: "right" }}
      >
        <Stack spacing={2} sx={{ p: 2, width: "min(340px, 95vw)" }}>
          <Typography variant="h6">Call settings</Typography>
          <DeviceSettings />
        </Stack>
      </Popover>
      {(capture.error || devices.error) && (
        <Alert
          severity="error"
          action={
            <Button
              disabled={capture.status === "requesting"}
              onClick={() => void requestMedia(capture.request)}
            >
              Retry capture
            </Button>
          }
        >
          {(capture.error || devices.error)?.message}
        </Alert>
      )}
      {agentState.error && (
        <Alert severity="error">{agentState.error.message}</Alert>
      )}
      {displayCapture.error && (
        <Alert severity="warning">
          Screen share: {displayCapture.error.message}
        </Alert>
      )}
      {reactionSendError && (
        <Alert severity="warning">Reaction: {reactionSendError.message}</Alert>
      )}
      {playbackErrors.size > 0 && (
        <Alert
          severity="warning"
          action={
            <Button
              onClick={() => {
                for (const [view, failure] of playbackErrors)
                  void recoverPlayback(view, failure);
              }}
            >
              Retry playback
            </Button>
          }
        >
          {[
            ...new Set(
              [...playbackErrors.values()].map(({ error }) => error.message),
            ),
          ].join(" ")}
        </Alert>
      )}
      <Box
        component="main"
        className="relative flex min-h-0 min-w-0 flex-1 flex-col gap-3 p-2 lg:flex-row lg:p-4"
      >
        <Paper
          className="relative grid min-h-0 min-w-0 flex-1 place-items-center overflow-hidden"
          sx={{ bgcolor: "#0b1220" }}
        >
          <Box sx={{ width: "100%", height: "100%", position: "relative" }}>
            {video(spotlight, "contain")}
            {spotlight && (
              <Chip
                size="small"
                label={spotlight.participantId}
                className="absolute! top-3 left-3 max-w-[80%]"
                sx={{ bgcolor: "#15233a", color: "white" }}
              />
            )}
            {reactions.map((reaction, index) => (
              <span
                key={reaction.key}
                aria-label={reaction.emoji}
                className="meet-reaction"
                onAnimationEnd={() => dismissReaction(reaction.key)}
                style={{ left: `${24 + (index % 5) * 13}%` }}
              >
                {reaction.emoji}
              </span>
            ))}
            <Stack
              direction="row"
              spacing={1}
              className="absolute bottom-4 left-1/2 -translate-x-1/2 rounded-lg bg-slate-900/90 p-1.5"
            >
              <IconButton
                aria-label={micOn ? "Mute microphone" : "Unmute microphone"}
                onClick={() => setMicOn((value) => !value)}
                className={
                  micOn
                    ? "bg-slate-700! text-white!"
                    : "bg-red-600! text-white!"
                }
              >
                {micOn ? <Icons.Mic size={22} /> : <Icons.MicOff size={22} />}
              </IconButton>
              <IconButton
                aria-label={cameraOn ? "Turn camera off" : "Turn camera on"}
                onClick={() => setCameraOn((value) => !value)}
                className={
                  cameraOn
                    ? "bg-slate-700! text-white!"
                    : "bg-red-600! text-white!"
                }
              >
                {cameraOn ? (
                  <Icons.Video size={22} />
                ) : (
                  <Icons.VideoOff size={22} />
                )}
              </IconButton>
              <IconButton
                title="Send a reaction"
                aria-label="Send a reaction"
                aria-expanded={Boolean(reactionAnchor)}
                onClick={(event) => setReactionAnchor(event.currentTarget)}
                sx={{ bgcolor: "#34465e", color: "white" }}
              >
                <Icons.SmilePlus size={22} />
              </IconButton>
            </Stack>
          </Box>
        </Paper>
        <Menu
          open={Boolean(reactionAnchor)}
          anchorEl={reactionAnchor}
          onClose={() => setReactionAnchor(null)}
        >
          {reactionEmojis.map((emoji) => (
            <MenuItem
              key={emoji}
              aria-label={`React with ${emoji}`}
              onClick={() => selectReaction(emoji)}
            >
              {emoji}
            </MenuItem>
          ))}
        </Menu>
        <Stack
          component="aside"
          spacing={1}
          className="h-[180px] min-h-0 w-full shrink-0 lg:h-full lg:w-52"
        >
          <Typography variant="overline" color="text.secondary">
            Participants on this page · {page ? participants.length : "…"}
          </Typography>
          <Stack direction="row" spacing={1}>
            <Button size="small" onClick={firstPage} disabled={!cursor?.length}>
              First page
            </Button>
            <Button
              size="small"
              disabled={!page?.hasMore}
              onClick={() => {
                if (page?.hasMore && page.nextCursor)
                  setCatalogScope({ room, cursor: page.nextCursor });
              }}
            >
              Next page
            </Button>
          </Stack>
          {!catalogState || catalogState.status === WatchStatus.Loading ? (
            <Typography role="status">Loading participants…</Typography>
          ) : null}
          {catalogState?.status === WatchStatus.Failed && (
            <Alert severity="error">
              {cursor?.length
                ? "This continuation is invalid or expired. Return to the First page."
                : "Unable to load participants. Leave and rejoin to try again."}{" "}
              {catalogState.error?.message}
            </Alert>
          )}
          {page && (
            <Typography variant="caption">
              {page.hasMore
                ? "More participants are available."
                : "End of this page list."}
            </Typography>
          )}
          <Stack
            direction={{ xs: "row", lg: "column" }}
            spacing={1}
            sx={{ overflow: "auto", flex: 1, minHeight: 0 }}
          >
            {participants.map((participant) => (
              <Chip
                key={participant.id()}
                size="small"
                label={
                  participant.id() === participantId
                    ? `${participant.id()} (you)`
                    : participant.id()
                }
              />
            ))}
            {spotlight && tile(null)}
            {remoteTracks
              .filter(
                (entry) => entry.publicationId !== spotlight?.publicationId,
              )
              .map((track) => tile(track))}
          </Stack>
        </Stack>
        {chatOpen && (
          <Paper
            component="aside"
            className="absolute inset-x-0 bottom-0 z-10 flex h-[min(65dvh,480px)] min-h-0 w-full shrink-0 flex-col lg:static lg:h-auto lg:w-80"
          >
            <Stack
              direction="row"
              className="items-center justify-between border-b border-slate-200 px-4 py-2"
            >
              <Typography variant="subtitle1">Chat</Typography>
              <IconButton
                aria-label="Close chat"
                onClick={() => setChatOpen(false)}
              >
                <Icons.X size={18} />
              </IconButton>
            </Stack>
            {chatError && (
              <Alert severity="error" onClose={clearChatError}>
                {chatError}
              </Alert>
            )}
            <Stack
              role="log"
              aria-label="Chat transcript"
              spacing={1.5}
              className="min-h-0 flex-1 overflow-y-auto p-4"
            >
              {!messages.length && (
                <Typography variant="body2" color="text.secondary">
                  No messages yet
                </Typography>
              )}
              {messages.map((message) => (
                <Box
                  key={
                    message.type === "local"
                      ? message.key
                      : `${message.publicationId}:${message.sequence}`
                  }
                  className={`max-w-[90%] ${message.participantId === participantId ? "self-end" : "self-start"}`}
                >
                  <Typography variant="caption" color="text.secondary">
                    {message.participantId === participantId
                      ? "You"
                      : message.participantId}
                  </Typography>
                  <Paper
                    elevation={0}
                    className={`break-words px-3 py-2 ${message.participantId === participantId ? "bg-blue-700! text-white!" : "bg-slate-100!"}`}
                  >
                    {message.value}
                  </Paper>
                </Box>
              ))}
            </Stack>
            <Stack
              component="form"
              direction="row"
              spacing={1}
              className="border-t border-slate-200 p-3"
              onSubmit={(event) => {
                event.preventDefault();
                void send();
              }}
            >
              <TextField
                size="small"
                fullWidth
                label="Message"
                value={draft}
                onChange={(event) => setDraft(event.target.value)}
              />
              <IconButton
                type="submit"
                color="primary"
                aria-label="Send message"
                disabled={!draft.trim() || sending || !participantId}
              >
                <Icons.Send size={20} />
              </IconButton>
            </Stack>
          </Paper>
        )}
      </Box>
    </Box>
  );
}
