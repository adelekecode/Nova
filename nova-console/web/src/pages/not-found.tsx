import { useTitle } from "../lib/hooks.ts";
import { LinkButton } from "../ui/basics.tsx";
import { PublicFooter, PublicHeader } from "./frame.tsx";

/** Without `home` it is a page of its own. With it, it is the content of one that has a frame already. */
export function NotFound({ home, name = "first page" }: { home?: string; name?: string }) {
  useTitle("Not found");
  // The console has a main part already, and this is inside it.
  const Part = home ? "div" : "main";
  const content = (
    <Part className="mx-auto flex w-full max-w-[1200px] flex-1 flex-col items-start justify-center px-5 py-20 sm:px-8 lg:px-12">
      <Flat />
      <h1 className="display mt-10 text-[clamp(2.6rem,5vw,4rem)]">There is nothing here</h1>
      <p className="mt-4 max-w-[46ch] text-[17px] text-muted">The address may be misspelled, or what was here is gone.</p>
      <LinkButton to={home ?? "/"} className="mt-8">Go to the {name}</LinkButton>
    </Part>
  );
  return home ? <div className="flex min-h-[70svh]">{content}</div> : <div className="flex min-h-svh flex-col"><PublicHeader />{content}<PublicFooter /></div>;
}

/** A light curve without a star: readings, and nothing in them. */
function Flat() {
  const dots = Array.from({ length: 90 }, (_, index) => [index * 5 + 2, 14 + 9 * Math.sin(index * 12.9898) * Math.cos(index * 4.1)] as const);
  return (
    <svg viewBox="0 0 452 28" className="w-full max-w-[40rem]" fill="var(--faint)" aria-hidden>
      {dots.map(([x, y]) => <circle key={x} cx={x} cy={y.toFixed(1)} r={1.2} />)}
    </svg>
  );
}
