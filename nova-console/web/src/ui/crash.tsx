import { Component, type ErrorInfo, type ReactNode } from "react";
import { useLocation } from "react-router";
import { Button } from "./basics.tsx";
import { Icon } from "./icons.tsx";

type Home = { to: string; label: string };
type Props = { children: ReactNode; place: string; home: Home };

/** Shows what went wrong instead of an empty page, when a page fails while it is drawn. */
class Catch extends Component<Props, { error?: unknown }> {
  state: { error?: unknown } = {};

  static getDerivedStateFromError(error: unknown) {
    return { error };
  }

  componentDidCatch(error: unknown, info: ErrorInfo) {
    console.error(error, info.componentStack);
  }

  // Another page may well work, so going there starts again.
  componentDidUpdate(before: Props) {
    if (this.state.error !== undefined && before.place !== this.props.place) this.setState({ error: undefined });
  }

  render() {
    const { error } = this.state;
    if (error === undefined) return this.props.children;
    // After a new version, the parts of the old one are gone, and only loading the page again helps.
    const isOld = error instanceof Error && /dynamically imported module|Importing a module script failed/i.test(error.message);
    const text = error instanceof Error ? `${error.name}: ${error.message}` : String(error);
    return (
      <div role="alert" className="grid min-h-svh place-items-center bg-ground px-5 py-12">
        <div className="w-full max-w-md rounded-xl border border-line bg-surface p-6 shadow-float sm:p-8">
          <Icon name="warning" size={24} className="text-danger" />
          <h1 className="title mt-4 text-xl">{isOld ? "There is a new version of Nova Console" : "Something went wrong on this page"}</h1>
          <p className="mt-2 text-sm text-muted">
            {isOld ? "Load the page again to use it." : "Your data is safe. Load the page again to go on. If it happens again, tell us what you did, with the details below."}
          </p>
          <div className="mt-6 flex flex-wrap gap-2">
            <Button icon="play" onClick={() => location.reload()}>Load again</Button>
            <a href={this.props.home.to} className="inline-flex h-9 items-center rounded-lg px-3.5 text-sm font-semibold text-muted hover:bg-sunken hover:text-ink">{this.props.home.label}</a>
          </div>
          {!isOld && (
            <details className="mt-6 text-[13px]">
              <summary className="text-muted">Details</summary>
              <pre className="mt-2 max-h-48 overflow-auto rounded-lg bg-sunken p-3 font-mono text-[12px] break-words whitespace-pre-wrap">{text}</pre>
            </details>
          )}
        </div>
      </div>
    );
  }
}

/** Catches what fails on a page. Each page starts again when somebody goes elsewhere. */
export function CrashGuard({ children, home = { to: "/app", label: "Go to my databases" } }: { children: ReactNode; home?: Home }) {
  const { pathname } = useLocation();
  return <Catch place={pathname} home={home}>{children}</Catch>;
}
