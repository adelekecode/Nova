import { useEffect, useRef, useState } from "react";
import type { StoredPoint } from "./sheet.ts";

/** What arrived since the last message. `left_out` points were too many to send, and only counted. */
export type News = { points: StoredPoint[]; left_out: number; is_behind: boolean };
export type Connection = "connecting" | "open" | "lost";

/** The server says something at least every 20 seconds. If it doesn't, the connection is dead. */
const SILENCE = 50_000;

/**
 * Listens to a WebSocket and connects again whenever it ends. `onOpen` is called each time, because points can have
 * arrived in between. A path of null listens to nothing.
 */
export function useLive(path: string | null, onNews: (news: News) => void, onOpen: () => void): Connection {
  const [state, setState] = useState<Connection>("connecting");
  const latest = useRef({ onNews, onOpen });
  latest.current = { onNews, onOpen };

  useEffect(() => {
    if (path === null) return;
    let socket: WebSocket | undefined, timer = 0, tries = 0, isOver = false;
    const connect = () => {
      const current = (socket = new WebSocket(`${location.protocol === "https:" ? "wss" : "ws"}://${location.host}/api${path}`));
      const expect = () => {
        clearTimeout(timer);
        timer = window.setTimeout(() => lose(), SILENCE);
      };
      // Closing can take long when the network is gone, so this doesn't wait for it.
      const lose = () => {
        if (isOver || socket !== current) return;
        socket = undefined;
        current.close();
        clearTimeout(timer);
        setState("lost");
        timer = window.setTimeout(connect, Math.min(1000 * 2 ** tries++, 15_000));
      };
      expect();
      current.onopen = () => {
        if (isOver || socket !== current) return;
        tries = 0;
        setState("open");
        latest.current.onOpen();
        expect();
      };
      current.onmessage = (event) => {
        if (isOver || socket !== current) return;
        expect();
        latest.current.onNews(JSON.parse(event.data) as News);
      };
      current.onclose = lose;
    };
    setState("connecting");
    connect();
    return () => {
      isOver = true;
      clearTimeout(timer);
      socket?.close();
    };
  }, [path]);
  return state;
}
