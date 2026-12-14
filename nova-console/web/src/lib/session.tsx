import { createContext, useContext, useEffect, type ReactNode } from "react";
import { get, type Session } from "./api.ts";
import { useResource, type Resource } from "./hooks.ts";

const Context = createContext<Resource<Session> | null>(null);

export function SessionProvider({ children }: { children: ReactNode }) {
  const session = useResource("session", (signal) => get<Session>("/session", signal));
  const { error, reload } = session;
  // Pages can't do much without it, so a server that was away for a moment shouldn't need a click.
  useEffect(() => {
    if (!error) return;
    const timer = setTimeout(reload, 8000);
    return () => clearTimeout(timer);
  }, [error, reload]);
  return <Context value={session}>{children}</Context>;
}

export const useSession = () => useContext(Context)!;

/** Keys of new databases, until the page is closed. They are shown once and can't be asked for again. */
export const newKeys = new Map<string, string>();
