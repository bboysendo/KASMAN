import { fileURLToPath } from "node:url";
import { cloudflare } from "@cloudflare/vite-plugin";
import tailwindcss from "@tailwindcss/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

// Tests need Node >= 22.13: worker tests run D1 on the built-in `node:sqlite` (unflagged since
// 22.13) and input tests use the global `navigator` (since Node 21). On older Node they fail with
// "No such built-in module: node:sqlite" / "navigator is not defined"; stop early with the fix.
if (process.env.VITEST) {
  const [major, minor] = process.versions.node.split(".").map(Number);
  if (major < 22 || (major === 22 && minor < 13)) {
    throw new Error(`Kasman tests need Node >= 22.13 (24 recommended); this is Node ${process.versions.node}. Switch with: nvm use 24.14.0`);
  }
}

export default defineConfig({
  // Tests import the Worker directly; the Cloudflare dev runtime is only for dev and build.
  plugins: [react(), tailwindcss(), process.env.VITEST ? [] : cloudflare()],
  resolve: process.env.VITEST ? { alias: { "cloudflare:workers": fileURLToPath(new URL("./worker/test-stubs/cloudflare-workers.ts", import.meta.url)) } } : {},
});
