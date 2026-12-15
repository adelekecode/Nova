import { useEffect, useRef, useState } from "react";
import { Icon } from "./icons.tsx";

type Heard = {
  readonly length: number;
  [index: number]: {
    readonly isFinal: boolean;
    readonly 0: { readonly transcript: string };
  };
};
type Recognition = {
  lang: string;
  continuous: boolean;
  interimResults: boolean;
  onresult: ((event: { readonly results: Heard }) => void) | null;
  onend: (() => void) | null;
  onerror: ((event: { readonly error: string }) => void) | null;
  start: () => void;
  stop: () => void;
  abort: () => void;
};
type Maker = new () => Recognition;

const Speech: Maker | undefined =
  typeof window === "undefined"
    ? undefined
    : ((
        window as unknown as {
          SpeechRecognition?: Maker;
          webkitSpeechRecognition?: Maker;
        }
      ).SpeechRecognition ??
      (window as unknown as { webkitSpeechRecognition?: Maker })
        .webkitSpeechRecognition);

/** Whether this browser can turn speech into text. */
export const canListen = Boolean(Speech);

/**
 * A button that writes what somebody says into a text field, after what is there already. The browser turns speech
 * into text. Where it can't, the button isn't there.
 */
export function VoiceButton({
  text,
  onText,
  disabled,
  className = "",
}: {
  text: string;
  onText: (text: string) => void;
  disabled?: boolean;
  className?: string;
}) {
  const [isListening, setListening] = useState(false);
  const [problem, setProblem] = useState<string>();
  const listener = useRef<Recognition>(undefined);
  const latest = useRef(onText);
  latest.current = onText;
  useEffect(() => () => listener.current?.abort(), []);
  if (!Speech) return null;

  const start = () => {
    const before = text.trimEnd();
    const recognition = new Speech();
    recognition.lang = navigator.language || "en-US";
    recognition.continuous = true;
    recognition.interimResults = true;
    recognition.onresult = ({ results }) => {
      let said = "";
      for (let index = 0; index < results.length; index++)
        said += results[index]![0].transcript;
      latest.current(`${before}${before && said ? " " : ""}${said.trim()}`);
    };
    recognition.onerror = ({ error }) =>
      setProblem(
        error === "not-allowed" || error === "service-not-allowed"
          ? "The browser may not use the microphone. Allow it in the address bar."
          : error === "no-speech"
            ? "Nothing was heard. Try again a little closer."
            : undefined,
      );
    recognition.onend = () => setListening(false);
    listener.current = recognition;
    setProblem(undefined);
    setListening(true);
    recognition.start();
  };
  const stop = () => listener.current?.stop();

  return (
    <span className="relative inline-flex">
      <button
        type="button"
        aria-label={isListening ? "Stop listening" : "Speak instead of typing"}
        aria-pressed={isListening}
        title={
          problem ??
          (isListening
            ? "Listening. Click to stop."
            : "Speak instead of typing")
        }
        disabled={disabled}
        onClick={isListening ? stop : start}
        className={`grid size-8 shrink-0 place-items-center rounded-lg transition-colors disabled:opacity-40 ${isListening ? "bg-danger text-ground" : problem ? "text-danger hover:bg-sunken" : "text-muted hover:bg-sunken hover:text-ink"} ${className}`}
      >
        {isListening && (
          <span
            aria-hidden
            className="absolute inset-0 animate-ping rounded-lg bg-danger opacity-30"
          />
        )}
        <Icon
          name={isListening ? "stop" : "mic"}
          size={16}
          className="relative"
        />
      </button>
      {problem && (
        <span role="status" className="sr-only">
          {problem}
        </span>
      )}
    </span>
  );
}
