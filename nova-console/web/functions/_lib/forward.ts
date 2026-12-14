/**
 * Passes a request on to the server, so that the browser only knows one address.
 *
 * The website and the server run at different companies. Browsers such as Safari don't send cookies from one site
 * to another, so signing in wouldn't work if pages asked the server directly.
 */
export async function forward({ request, env }: { request: Request; env: { SERVER_URL?: string } }): Promise<Response> {
  const problem = (status: number, message: string) =>
    Response.json({ error: { code: "SERVER_UNAVAILABLE", message } }, { status, headers: { "Cache-Control": "no-store" } });
  if (!env.SERVER_URL) return problem(500, "SERVER_URL isn't set at Cloudflare Pages.");

  const { pathname, search } = new URL(request.url);
  const asked = new Request(new URL(pathname + search, env.SERVER_URL), request);
  try {
    // Signing in answers with redirects to GitHub and back. The browser has to follow those, not this function.
    return await fetch(asked, { redirect: "manual" });
  } catch {
    return problem(502, "The server can't be reached. Please try again in a moment.");
  }
}
