import { Link } from "react-router";
import { useTitle } from "../lib/hooks.ts";
import { REPOSITORY } from "../pages/frame.tsx";
import { Icon } from "../ui/icons.tsx";
import { site } from "./content.ts";
import { Blocks, Text } from "./render.tsx";
import { OnThisPage } from "./shell.tsx";
import type { Page } from "./site.ts";

const TOP = { id: "content", level: 2, text: "Start of the page" };

export function Article({ page }: { page: Page }) {
  useTitle(page.title);
  const at = site.pages.indexOf(page);
  const [before, after] = [site.pages[at - 1], site.pages[at + 1]];
  const [lead, ...rest] = page.blocks;
  // A long reference has more small headings than a list can show.
  const small = page.headings.filter((heading) => heading.level === 2).length + page.headings.filter((heading) => heading.level === 3).length > 22 ? 2 : 3;
  const headings = page.headings.filter((heading) => heading.level <= small);
  return (
    <div className="xl:grid xl:grid-cols-[minmax(0,1fr)_16.5rem]">
      <main id="content" tabIndex={-1} className="mx-auto w-full max-w-[46rem] scroll-mt-20 px-5 pt-9 pb-24 outline-none sm:px-8 lg:pt-14">
        <article>
          <p className="text-sm text-muted">{page.group}</p>
          <h1 className="display mt-2 text-[clamp(2.1rem,5vw,3rem)]">{page.title}</h1>
          <div className="text-[1.0625rem] leading-[1.7] text-ink/90">
            {lead?.type === "paragraph" && <p className="mt-5 mb-8 text-[1.25rem] leading-[1.55] text-muted"><Text parts={lead.children} /></p>}
            {headings.length > 1 && (
              <details className="group my-8 border-y border-line text-[15px] xl:hidden">
                <summary className="flex list-none items-center justify-between py-3 font-semibold [&::-webkit-details-marker]:hidden">On this page<Icon name="down" size={16} className="text-faint transition-transform group-open:rotate-180" /></summary>
                <ul className="pb-3">{headings.map((heading) => <li key={heading.id}><a href={`#${heading.id}`} className={`block py-1.5 text-muted hover:text-ink ${heading.level > 2 ? "pl-5" : ""}`}>{heading.text}</a></li>)}</ul>
              </details>
            )}
            <Blocks blocks={lead?.type === "paragraph" ? rest : page.blocks} />
          </div>
        </article>
        {page.files.length > 0 && (
          <p className="mt-16 text-sm text-muted">
            {page.files.length > 1 ? "Parts of this page come" : "Most of this page comes"} from Nova's repository: {page.files.map((file, index) => (
              <span key={file}>{index > 0 && ", "}<a href={`${REPOSITORY}/blob/main/${file}`} className="underline underline-offset-2 hover:text-ink">{file}</a></span>
            ))}
          </p>
        )}
        <nav aria-label="Previous and next page" className="mt-12 grid grid-cols-2 gap-6 border-t border-line pt-6">
          {before ? <Link to={`/docs/${before.slug}`} className="group"><span className="block text-sm text-muted">Previous</span><span className="title mt-1 block text-lg group-hover:text-accent">{before.title}</span></Link> : <span />}
          {after && <Link to={`/docs/${after.slug}`} className="group text-right"><span className="block text-sm text-muted">Next</span><span className="title mt-1 block text-lg group-hover:text-accent">{after.title}</span></Link>}
        </nav>
      </main>
      <aside className="sticky top-14 hidden h-[calc(100svh-3.5rem)] overflow-y-auto py-14 pr-6 [scrollbar-width:none] xl:block">
        {headings.length > 1 && <OnThisPage key={page.slug} headings={headings[0] ? headings : [TOP]} />}
      </aside>
    </div>
  );
}
