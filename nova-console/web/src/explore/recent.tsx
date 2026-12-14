import { useEffect, useState } from "react";
import { Link } from "react-router";
import { periodText } from "../charts/line-chart.tsx";
import { Menu, menuItem } from "../ui/basics.tsx";
import { EARLIER, RANGES, readView, showText, writeView, type View } from "./view.ts";

const LIMIT = 8;
const placeOf = (database: string) => `nova-recent-${database}`;

function load(database: string): string[] {
  try {
    const found: unknown = JSON.parse(localStorage.getItem(placeOf(database)) ?? "[]");
    return Array.isArray(found) ? found.filter((one) => typeof one === "string").slice(0, LIMIT) : [];
  } catch { return []; }
}

const AS = { stack: "stacked", heat: "as a heat map", table: "as a table" };
const forText = ({ by }: View) => (by === "*" ? ", all together" : by ? ` for each ${by}` : "");
const whereText = ({ where }: View) => where.map(({ label, value, isNot }) => `${label} is ${isNot ? "not " : ""}${value}`).join(" and ");

/** The views that somebody looked at for a while, with the latest first. They stay in this browser. */
export function useRecent(database: string, view: View, hasPoints: boolean): string[] {
  const [views, setViews] = useState(() => load(database));
  const key = writeView(view).toString();
  useEffect(() => {
    if (!hasPoints) return;
    const timer = setTimeout(() => {
      const next = [key, ...load(database).filter((other) => other !== key)].slice(0, LIMIT);
      try { localStorage.setItem(placeOf(database), JSON.stringify(next)); } catch { /* Then they last until the page is closed. */ }
      setViews(next);
    }, 4000);
    return () => clearTimeout(timer);
  }, [database, key, hasPoints]);
  return views.filter((other) => other !== key);
}

export function RecentViews({ views, align = "right" }: { views: string[]; align?: "left" | "right" }) {
  if (!views.length) return null;
  return (
    <Menu label="Recent views" align={align} side={align === "left" ? "above" : "below"} button={<span className="inline-flex h-8 items-center rounded-md px-2.5 text-[13px] font-semibold text-muted transition-colors hover:bg-sunken hover:text-ink">Recent</span>}>
      <ul className="w-80 max-w-[80vw]">
        {views.map((text) => {
          const view = readView(new URLSearchParams(text), "");
          return (
            <li key={text}>
              <Link to={`?${text}`} className={`${menuItem} h-auto! flex-col items-start! gap-0! py-1.5`}>
                <span className="w-full truncate"><span className="font-mono text-[13px]">{view.metric}</span></span>
                <span className="w-full truncate text-[13px] font-normal text-muted">
                  {showText(view)}{forText(view)}, {view.period ? periodText(...view.period) : `last ${RANGES[view.range]!.name}`}{view.where.length > 0 && `, ${whereText(view)}`}{view.compare && `, beside ${EARLIER[view.compare]!.name}`}{view.form && `, ${AS[view.form]}`}
                </span>
              </Link>
            </li>
          );
        })}
      </ul>
    </Menu>
  );
}
