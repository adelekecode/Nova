// Everything that the server needs on Railway. README.md has the steps.
//
//   railway config plan     shows what would change
//   railway config apply    changes it
//
// No secrets belong in here. `preserve()` keeps what was set at Railway.
import {
  defineRailway,
  github,
  postgres,
  preserve,
  project,
  service,
  volume,
} from "railway/iac";

const region = "europe-west4-drams3a";

export default defineRailway(() => {
  const accounts = postgres("postgres");
  // The databases of all users. Deleting this deletes them, and there is no other copy.
  const databases = volume("databases", { region, sizeMB: 5_000 });

  const server = service("server", {
    source: github("adelekecode/Nova", { branch: "main" }),
    build: {
      builder: "DOCKERFILE",
      // The folder to build in stays the whole repository, because the image contains Nova itself.
      dockerfilePath: "nova-console/server/Dockerfile",
      watchPatterns: ["nova-console/server/**", "crates/**", "Cargo.lock"],
    },
    deploy: {
      healthcheckPath: "/health",
      healthcheckTimeout: 120,
      restartPolicyType: "ALWAYS",
      // Time for all databases to write everything to disk before a new version starts. Railway's own default is 0.
      drainingSeconds: 60,
      // There can only be one: each database is a process with files on the volume.
      multiRegionConfig: { [region]: { numReplicas: 1 } },
    },
    volumeMounts: { "/data": databases },
    env: {
      DATABASE_URL: accounts.env.DATABASE_URL,
      WEB_URL: preserve(),
      GITHUB_CLIENT_ID: preserve(),
      GITHUB_CLIENT_SECRET: preserve(),
      // Railway's volumes belong to root, and the image otherwise runs as a user who couldn't write to them.
      RAILWAY_RUN_UID: "0",
    },
  });

  return project("nova-console", { resources: [accounts, databases, server] });
});
