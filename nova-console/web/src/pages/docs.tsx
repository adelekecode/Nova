import { useEffect, useState } from "react";
import { Route, Routes, useLocation, useParams } from "react-router";
import { site } from "../docs/content.ts";
import { Home } from "../docs/home.tsx";
import { Article } from "../docs/page.tsx";
import { Shell } from "../docs/shell.tsx";
import { NotFound } from "./not-found.tsx";

export default function Docs() {
  const [isSearching, setSearching] = useState(false);
  const { hash } = useLocation();

  useEffect(() => {
    const press = (event: KeyboardEvent) => {
      const isTyping = event.target instanceof HTMLElement && (event.target.isContentEditable || /^(INPUT|TEXTAREA|SELECT)$/.test(event.target.tagName));
      const isWanted = event.key.toLowerCase() === "k" ? event.metaKey || event.ctrlKey : event.key === "/" && !isTyping && !event.metaKey && !event.ctrlKey;
      if (isWanted) (event.preventDefault(), setSearching(true));
    };
    addEventListener("keydown", press);
    // These pages are loaded after the rest, when the website has already looked for the place in the address.
    if (hash) document.getElementById(decodeURIComponent(hash.slice(1)))?.scrollIntoView();
    return () => removeEventListener("keydown", press);
  }, []);

  const openSearch = () => setSearching(true);
  return (
    <Shell openSearch={openSearch} isSearching={isSearching} closeSearch={() => setSearching(false)}>
      <Routes>
        <Route index element={<Home openSearch={openSearch} />} />
        <Route path=":slug" element={<Found />} />
        <Route path="*" element={<NotFound home="/docs" name="docs" />} />
      </Routes>
    </Shell>
  );
}

function Found() {
  const { slug } = useParams();
  const page = site.pages.find((page) => page.slug === slug);
  return page ? <Article key={page.slug} page={page} /> : <NotFound home="/docs" name="docs" />;
}
