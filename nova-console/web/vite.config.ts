import tailwindcss from "@tailwindcss/vite";
import react from "@vitejs/plugin-react";
import { defineConfig, loadEnv, type Plugin } from "vite";

/**
 * Headers that Cloudflare Pages sends with the website. The policy names everything that a page may load, so
 * that something smuggled into one can't send data elsewhere.
 */
function headers(serverUrl: string, isAdmin: boolean): Plugin {
  const policy = [
    "default-src 'self'",
    // The admin site only asks through its own address.
    isAdmin ? "connect-src 'self'" : `connect-src 'self' ${serverUrl}`,
    "img-src 'self' data: https://avatars.githubusercontent.com",
    // Styles in elements are needed for positions in charts.
    "style-src 'self' 'unsafe-inline'",
    "frame-ancestors 'none'", "base-uri 'none'", "form-action 'self'", "object-src 'none'",
  ].join("; ");
  return {
    name: "headers",
    apply: "build",
    generateBundle() {
      this.emitFile({
        type: "asset",
        fileName: "_headers",
        source: `/*\n  Content-Security-Policy: ${policy}\n  X-Content-Type-Options: nosniff\n  Referrer-Policy: same-origin\n${isAdmin ? "  X-Robots-Tag: noindex, nofollow\n" : ""}\n/assets/*\n  Cache-Control: public, max-age=31536000, immutable\n`,
      });
    },
  };
}

/** Another shell in the same page: the admin site begins with a file of its own, and never loads the website's. */
const adminShell: Plugin = {
  name: "admin-shell",
  transformIndexHtml: {
    order: "pre",
    handler: (html) => html
      .replace("/src/main.tsx", "/src/admin/main.tsx")
      .replace("<title>Nova</title>", "<title>Nova Admin</title>")
      .replace(/<meta name="description"[^>]*>/, '<meta name="robots" content="noindex, nofollow" />'),
  },
};

// One set of settings for both sites. `--mode admin` chooses the shell, as `npm run build:admin` does.
export default defineConfig(({ mode }) => {
  const isAdmin = mode === "admin";
  const serverUrl = loadEnv(mode, import.meta.dirname, "SERVER_URL").SERVER_URL;
  if (!serverUrl) throw new Error("SERVER_URL is not set. Copy .env.example to .env, or set it at Cloudflare Pages.");
  const origin = new URL(serverUrl).origin;
  return {
    plugins: [react(), tailwindcss(), headers(origin, isAdmin), isAdmin && adminShell],
    define: { __SERVER_URL__: JSON.stringify(origin) },
    // Small files stay files, because the policy only allows those of the website's own address.
    // Each site has a folder of its own, so that neither is ever deployed in place of the other.
    build: { assetsInlineLimit: 0, outDir: isAdmin ? "dist-admin" : "dist" },
    // What functions/ does at Cloudflare. The port is the one in the GitHub app for local work.
    server: {
      port: isAdmin ? 4410 : 4400, strictPort: true,
      // The docs show the repository's own documents, and the page of benchmarks its results.
      fs: { allow: [".", "../../docs", "../../clients", "../../crates/client", "../../README.md", "../../benchmarks/results"] },
      proxy: { "/api": { target: origin, changeOrigin: true, ws: true }, "/auth": origin },
    },
  };
});
