import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { BrowserRouter, Navigate, Route, Routes } from "react-router";
import "../app.css";
import { CrashGuard } from "../ui/crash.tsx";
import { ActivityPage } from "./activity.tsx";
import { DatabasesPage } from "./databases.tsx";
import { OverviewPage } from "./overview.tsx";
import { PeoplePage } from "./people.tsx";
import { ServerPage } from "./server.tsx";
import { AdminShell } from "./shell.tsx";

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <BrowserRouter>
      <CrashGuard home={{ to: "/", label: "Go to the overview" }}>
        <Routes>
          <Route element={<AdminShell />}>
            <Route index element={<OverviewPage />} />
            <Route path="databases" element={<DatabasesPage />} />
            <Route path="people" element={<PeoplePage />} />
            <Route path="activity" element={<ActivityPage />} />
            <Route path="server" element={<ServerPage />} />
            <Route path="*" element={<Navigate to="/" replace />} />
          </Route>
        </Routes>
      </CrashGuard>
    </BrowserRouter>
  </StrictMode>,
);
