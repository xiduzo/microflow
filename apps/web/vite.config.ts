import tailwindcss from "@tailwindcss/vite";
import { tanstackRouter } from "@tanstack/router-plugin/vite";
import react from "@vitejs/plugin-react";
import path from "node:path";
import { defineConfig, type Plugin } from "vite";
import { routePreloadPlugin } from "./vite-plugins/route-preload";

/**
 * Vite plugin to redirect zod imports from @tscircuit/* packages to zod 3.x.
 * This isolates tscircuit's Zod 3.x dependency from the app's Zod 4.x.
 *
 * The "zod3" package is an npm alias for "zod@3" defined in package.json.
 */
function tscircuitZodPlugin(): Plugin {
  return {
    name: "tscircuit-zod-redirect",
    enforce: "pre",
    async resolveId(source, importer, options) {
      if (
        source === "zod" &&
        importer &&
        (importer.includes("@tscircuit") || importer.includes("tscircuit"))
      ) {
        // Let Vite resolve "zod3" (the npm alias) through its normal pipeline
        const resolved = await this.resolve("zod3", importer, {
          ...options,
          skipSelf: true,
        });
        return resolved;
      }
      return null;
    },
  };
}

export default defineConfig({
  plugins: [
    tscircuitZodPlugin(),
    tailwindcss(),
    tanstackRouter({ autoCodeSplitting: true }),
    react(),
    // index.html starts fetching the opened route's chunks and the fonts.
    routePreloadPlugin({
      routesDir: path.resolve(__dirname, "./src/routes"),
      required: [
        "",
        "community",
        "community/$flowId",
        "flow/$flowId",
        "flow/$flowId/graph",
        "flow/$flowId/code",
        "flow/$flowId/circuit",
        "flow/$flowId/settings",
      ],
    }),
  ],
  resolve: {
    alias: {
      "@": path.resolve(__dirname, "./src"),
    },
  },
  server: {
    port: 3001,
    allowedHosts: ["microflow.tech"],
  },
});
