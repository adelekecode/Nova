import { lazy, StrictMode, Suspense, useEffect } from "react";
import { createRoot } from "react-dom/client";
import { BrowserRouter, Route, Routes, useLocation } from "react-router";
import "./app.css";
import { SessionProvider } from "./lib/session.tsx";
import { CrashGuard } from "./ui/crash.tsx";
import { Landing } from "./pages/landing.tsx";
import { NotFound } from "./pages/not-found.tsx";
import { SignIn } from "./pages/sign-in.tsx";

// Most visitors of the first page never open the console, so it is loaded when it is needed.
const Docs = lazy(() => import("./pages/docs.tsx"));
const Console = lazy(() => import("./pages/console.tsx"));
const Benchmarks = lazy(() => import("./pages/benchmarks.tsx").then((module) => ({ default: module.Benchmarks })));

// After a new version is out, the parts of the old one are gone, and an open page can't load them. Loading the page
// again gets the new version. Not more than once in a short time, so a real problem shows instead of a loop.
addEventListener("vite:preloadError", (event) => {
  const key = "nova-reloaded-at", last = Number(sessionStorage.getItem(key));
  if (Date.now() - last < 30_000) return;
  sessionStorage.setItem(key, String(Date.now()));
  event.preventDefault();
  location.reload();
});

function ScrollToStart() {
  const { pathname, hash } = useLocation();
  useEffect(() => void (hash ? document.getElementById(hash.slice(1))?.scrollIntoView() : scrollTo(0, 0)), [pathname, hash]);
  return null;
}

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <BrowserRouter>
      <SessionProvider>
        <ScrollToStart />
        <CrashGuard>
        <Suspense>
          <Routes>
            <Route index element={<Landing />} />
            <Route path="signin" element={<SignIn />} />
            <Route path="benchmarks" element={<Benchmarks />} />
            <Route path="docs/*" element={<Docs />} />
            <Route path="app/*" element={<Console />} />
            <Route path="*" element={<NotFound />} />
          </Routes>
        </Suspense>
        </CrashGuard>
      </SessionProvider>
    </BrowserRouter>
  </StrictMode>,
);
