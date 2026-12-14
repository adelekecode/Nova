import { Link, useMatch } from "react-router";
import { forget, useJobs, type Job } from "../import/jobs.ts";
import { count, plural } from "../lib/format.ts";
import { IconButton } from "../ui/basics.tsx";
import { Icon } from "../ui/icons.tsx";

export const Progress = ({ job }: { job: Job }) => (
  <div className="mt-1.5 h-1.5 overflow-hidden rounded-full bg-sunken">
    <div
      className={`h-full rounded-full transition-[width] ${job.state === "stopped" ? "bg-faint" : "bg-accent"}`}
      style={{
        width: `${(job.sent / Math.max(job.summary.points, 1)) * 100}%`,
      }}
    />
  </div>
);

/** What became of each import, on every page but its own. */
export function RunningImports({ current }: { current?: string }) {
  const own = useMatch("/app/:id/import")?.params.id;
  const jobs = [...useJobs().values()].filter((job) => job.database.id !== own);
  if (!jobs.length) return null;
  return (
    <ul
      aria-label="Imports"
      className="col-span-full space-y-2 max-lg:pb-2.5 lg:row-start-4"
    >
      {jobs.map((job) => (
        <li
          key={job.database.id}
          className="relative rounded-md border border-line bg-ground hover:border-line-strong"
        >
          <Link
            to={`/app/${job.database.id}/import`}
            className="block rounded-md px-3 py-2.5 text-[13px]"
          >
            <span className="flex items-center gap-2 font-semibold">
              {job.state === "done" ? (
                <Icon name="check" size={16} className="shrink-0 text-good" />
              ) : job.state === "stopped" ? (
                <Icon
                  name="warning"
                  size={16}
                  className="shrink-0 text-warning"
                />
              ) : (
                <Icon name="file" size={16} className="shrink-0 text-accent" />
              )}
              <span
                className={`min-w-0 truncate ${job.state === "sending" ? "" : "pr-7"}`}
              >
                {job.name}
              </span>
            </span>
            <span className="figures mt-1 block text-muted" role="status">
              {job.state === "done"
                ? `${plural(job.sent, "point")} stored`
                : job.state === "stopped"
                  ? job.error
                    ? "Stopped by a problem"
                    : "Stopped"
                  : job.isWaiting
                    ? "Waiting for the server…"
                    : `${count(job.sent)} of ${count(job.summary.points)} stored`}
              {job.database.id !== current && ` in ${job.database.name}`}
            </span>
            {job.state !== "done" && <Progress job={job} />}
          </Link>
          {job.state !== "sending" && (
            <span className="absolute top-0.5 right-0.5">
              <IconButton
                icon="close"
                label={
                  job.state === "done"
                    ? "Hide this"
                    : "Don't go on with this import"
                }
                onClick={() => forget(job.database.id)}
              />
            </span>
          )}
        </li>
      ))}
    </ul>
  );
}
