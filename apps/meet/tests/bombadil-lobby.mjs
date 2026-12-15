import { always } from "@antithesishq/bombadil";
import {
  actions,
  extract,
  registerCustomAction,
} from "@antithesishq/bombadil/browser";

const endpointSelector = 'input[name="endpoint"]';
const invalidEndpoints = [
  "not-a-url",
  "ftp://127.0.0.1",
  "http://127.0.0.1/?q",
];
const validationMessage =
  "Enter an absolute HTTP(S) URL without query or fragment.";
const lobby = extract(({ document, window }) => {
  const input = document.querySelector(endpointSelector);
  const submit = input?.form?.querySelector('button[type="submit"]');
  const helper = document.getElementById(
    input?.getAttribute("aria-describedby") ?? "",
  );
  return {
    // Static HTML has the form before React can handle an edit. The App
    // Router mounts its live region on the client after hydration.
    ready: Boolean(
      document.querySelector("next-route-announcer") &&
        input &&
        submit &&
        document.querySelector("main h1")?.textContent === "Ready to join?",
    ),
    invalid: invalidEndpoints.includes(input?.value),
    corrected: input?.value === window.location.origin,
    error: input?.getAttribute("aria-invalid") === "true",
    helper: helper?.textContent === validationMessage,
    disabled: submit?.disabled === true,
    completed: document.documentElement.dataset.meetFixtureComplete === "true",
  };
});

const setEndpoint = (name, value) =>
  registerCustomAction(name, async (document, window, index) => {
    const input = document.querySelector(endpointSelector);
    if (!input) throw new Error("Meet endpoint field not found");
    const { set } = Object.getOwnPropertyDescriptor(
      window.HTMLInputElement.prototype,
      "value",
    );
    set.call(input, value(window, index));
    input.dispatchEvent(new window.Event("input", { bubbles: true }));
    // Read the render after React receives the edit, not the write to the input.
    await new Promise((resolve) =>
      window.requestAnimationFrame(() => window.requestAnimationFrame(resolve)),
    );
  });
const makeInvalid = setEndpoint(
  "meet.invalid-endpoint",
  (_, index) => invalidEndpoints[index],
);
const correct = setEndpoint(
  "meet.corrected-endpoint",
  (window) => window.location.origin,
);
const finish = (name) =>
  registerCustomAction(name, async (document) => {
    document.documentElement.dataset.meetFixtureComplete = "true";
  });
const observeRecovery = finish("meet.checked-recovery");
const leaveUntouched = finish("meet.left-endpoint-alone");

export const driveLobby = actions(() => {
  const state = lobby.current;
  if (!state.ready) return ["Wait"];
  if (state.corrected) return [observeRecovery()];
  return state.invalid ? [correct()] : [makeInvalid(0)];
});

export const keepEndpoint = actions(() =>
  lobby.current.ready ? [leaveUntouched()] : ["Wait"],
);

export const exploreLobby = actions(() => {
  if (!lobby.current.ready) return ["Wait"];
  if (lobby.current.invalid) return [correct()];
  return invalidEndpoints.map((_, index) => makeInvalid(index));
});

export const endpointValidation = always(() => {
  const state = lobby.current;
  if (state.invalid)
    return state.ready && state.error && state.helper && state.disabled;
  if (state.corrected) return state.ready && !state.error && !state.helper;
  return true;
});

// Only fixed runs use this sentinel to stop immediately on a completed script.
export const scenarioIncomplete = always(() => !lobby.current.completed);

export const invertedValidation = always(
  () => !lobby.current.invalid || !lobby.current.helper,
);
