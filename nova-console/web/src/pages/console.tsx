import { ActivityPage } from "../console/activity.tsx";
import { AlertsPage } from "../console/alerts.tsx";
import { Navigate, Route, Routes } from "react-router";
import { Databases } from "../console/databases.tsx";
import { AccountPage } from "../console/account.tsx";
import { BillingPage } from "../console/billing.tsx";
import { Connect } from "../console/connect.tsx";
import { DashboardsPage } from "../console/dashboards.tsx";
import { DataPage } from "../console/data.tsx";
import { Explore } from "../console/explore.tsx";
import { ImportPage } from "../console/import.tsx";
import { Overview } from "../console/overview.tsx";
import { QueryPage } from "../console/query.tsx";
import { SettingsPage } from "../console/settings.tsx";
import { DatabaseFrame, Page, Shell, Waiting } from "../console/shell.tsx";
import { messageOf } from "../lib/api.ts";
import { useSession } from "../lib/session.tsx";
import { Problem } from "../ui/basics.tsx";
import { NotFound } from "./not-found.tsx";

export default function Console() {
  const { data: session, error, reload } = useSession();
  if (!session) return error ? <div className="mx-auto max-w-lg p-8"><Problem onRetry={reload}>{messageOf(error)}</Problem></div> : <Page><Waiting /></Page>;
  if (!session.user) return <Navigate to="/signin" replace />;
  return (
    <Routes>
      <Route element={<Shell user={session.user} />}>
        <Route index element={<Databases />} />
        <Route path="billing" element={<BillingPage />} />
        <Route path="account" element={<AccountPage />} />
        <Route path=":id" element={<DatabaseFrame />}>
          <Route index element={<Overview />} />
          <Route path="explore" element={<Explore />} />
          <Route path="dashboards/:dashboard?" element={<DashboardsPage />} />
          <Route path="alerts" element={<AlertsPage />} />
          <Route path="data" element={<DataPage />} />
          <Route path="query" element={<QueryPage />} />
          <Route path="import" element={<ImportPage />} />
          <Route path="connect" element={<Connect />} />
          <Route path="activity" element={<ActivityPage />} />
          <Route path="settings" element={<SettingsPage />} />
        </Route>
        <Route path="*" element={<NotFound home="/app" name="console" />} />
      </Route>
    </Routes>
  );
}
