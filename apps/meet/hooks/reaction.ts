import { useRef, useState } from "react";
import {
  AgentError,
  DataDelivery,
  usePublish,
  type Agent,
  DataEvent,
} from "@pulsebeam/react";
import { decodeText, encodeText } from "@/lib/data-codec";

export const reactionEmojis = ["👍", "❤️", "😂", "😮", "👏", "🔥"];
type Reaction = { key: string; emoji: string };

export function useReaction(agent: Agent) {
  const publication = usePublish(agent.data("reactions"), null, {
    delivery: DataDelivery.Unreliable,
  });
  const [reactions, setReactions] = useState<Reaction[]>([]);
  const localKeys = useRef(0);
  const add = (value: Reaction) =>
    setReactions((current) => [...current, value].slice(-20));

  return {
    reactions,
    sendError: publication?.state().sendError,
    onEvent(event: DataEvent) {
      if (
        !DataEvent.Message.instanceOf(event) ||
        event.inner.participantId === agent.state().participantId ||
        event.inner.delivery !== DataDelivery.Unreliable
      )
        return;
      const emoji = decodeText(event.inner.data);
      if (emoji !== null && reactionEmojis.includes(emoji)) {
        add({
          key: `${event.inner.publicationId}:${event.inner.sequence}`,
          emoji,
        });
      }
    },
    dismiss(key: string) {
      setReactions((current) => current.filter((item) => item.key !== key));
    },
    async send(emoji: string) {
      if (
        !agent.state().participantId ||
        !publication ||
        !reactionEmojis.includes(emoji)
      )
        return;
      const key = `local:${localKeys.current++}`;
      const payload = encodeText(emoji);
      try {
        await publication.send(payload);
        add({ key, emoji });
      } catch (error) {
        if (!AgentError.Operation.instanceOf(error)) reportError(error);
      }
    },
  };
}
